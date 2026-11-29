import { useState, useRef, useEffect, useCallback, useMemo } from 'react';
import { activateOnKey } from '../../lib/a11y';
import type { ReactNode } from 'react';
import { ragSearchAndStream, agentChat, cancelAgentTurn, saveChatMessage, readMarkdownFile, emitRefreshEvent, exportChatSession, resolveRagSearchMode, ragNeedsQueryEmbedding, deleteChatMessagesFrom, estimateAgentContextTokens } from '../../lib/tauri';
import type { SearchMode, AgentEvent, SearchResult, PlanStep, ContextPackageSummary, TaskCommitment, AgentContextEstimate } from '../../lib/tauri';
import { useApp } from '../../contexts/AppContext';
import {
  IconSend, IconGlobe, IconNetwork, IconLink, IconCanvas, IconSliders,
  IconChart, IconSparkle, IconTimeline, IconContradicted, IconClipboard,
  IconEdit, IconSearch, IconFile, IconX, IconRobot, IconTrash, IconChevronDown,
} from '../icons';
import { t, getLang } from '../../lib/i18n';
import { isLlmConfigured } from '../../lib/backgroundOrganize';
import { describeError } from '../../lib/userErrors';

import { listen } from '@tauri-apps/api/event';
import { useChatSessions } from './useChatSessions';
import type { Message, TimelineEntry, ToolCallInfo } from './useChatSessions';

import { SessionListPanel } from './SessionListPanel';
import { KnowledgePanel } from './KnowledgePanel';
import { ChatHeader } from './ChatHeader';
import { ChatMessageList } from './ChatMessageList';
import { Modal } from '../common/Modal';
import { pickAgentFinalAnswer, isOrchestrationNoise, stripReportFromTimeline, finalizeAgentTimeline, stripRecoveryEcho, isAgentAnswerStream, initialAgentTimeline } from './agentAnswer';

const SEARCH_MODES: { key: SearchMode; label: string; labelZh: string }[] = [
  { key: 'hybrid', label: 'Hybrid', labelZh: '混合' },
  { key: 'vector', label: 'Vector', labelZh: '向量' },
  { key: 'fts', label: 'FTS', labelZh: '全文' },
];

/** Turn ended — in_progress steps are done (mark as done). */
function settlePlanSteps(steps?: PlanStep[]): PlanStep[] | undefined {
  if (!steps?.length) return steps;
  return steps.map((s) =>
    s.status === 'in_progress' ? { ...s, status: 'done' as const } : s,
  );
}

/** Stop spinners / running tools when the user cancels or the turn errors out. */
function finalizeAgentTraceOnInterrupt(msg: Message): Message {
  const now = new Date();
  const toolCalls = msg.toolCalls?.map((tc) =>
    tc.status === 'running' || tc.status === 'pending'
      ? {
          ...tc,
          status: 'error' as const,
          endTime: now,
          result: tc.result || 'Interrupted',
        }
      : tc
  );
  const agentTimeline = msg.agentTimeline?.map((e) => {
    if (e.type === 'tool_call' && e.toolCall) {
      const updated = toolCalls?.find((t) => t.id === e.toolCall!.id);
      return updated ? { ...e, toolCall: updated } : e;
    }
    return e;
  });
  return {
    ...msg,
    streaming: false,
    answerStreaming: false,
    toolCalls,
    agentTimeline,
    agentInterrupted: true,
  };
}

const WORKFLOW_TEMPLATES: Record<string, {
  id: string;
  icon: ReactNode;
  label: string;
  labelZh: string;
  prompt: string;
  promptZh: string;
  description: string;
  descriptionZh: string;
}[]> = {
  graph: [
    {
      id: 'explore-cluster',
      icon: <IconNetwork size={15} />,
      label: 'Analyze Cluster',
      labelZh: '分析这个簇',
      prompt: 'Analyze the main clusters in my knowledge graph: identify hub nodes, explain how the notes relate, and suggest how to strengthen or expand each cluster.',
      promptZh: '请对当前知识图谱中的主要聚类（簇）进行结构与关联分析，找出其中的核心枢纽节点，解释各卡片间的概念关系，并建议如何补全或丰富该簇。',
      description: 'Deep-dive into nodes and links in the selected graph cluster',
      descriptionZh: '深入分析当前图谱中选中簇的各节点及关联结构'
    },
    {
      id: 'suggest-connections',
      icon: <IconLink size={15} />,
      label: 'Complete Links',
      labelZh: '补全缺失连接',
      prompt: 'Review my knowledge graph and find note pairs that are semantically related but not yet linked with wikilinks. List each pair with a clear reason to connect them.',
      promptZh: '分析当前的知识图谱，寻找语义高度相关但尚未建立 Wikilink 链接的笔记对，并列出推荐连接的具体理由。',
      description: 'Find semantically related notes missing links and suggest connections',
      descriptionZh: '寻找语义相关但未连接的卡片并推荐连线'
    },
    {
      id: 'canvas-from-topic',
      icon: <IconCanvas size={15} />,
      label: 'Board from Topic',
      labelZh: '以话题创建画布',
      prompt: 'Using “[enter a topic, e.g. deep learning]” as the center, pull all related notes from my vault and build a visual canvas with logical connections.',
      promptZh: '请以 “在此输入主题（如：深度学习）” 为中心，自动抓取我笔记库中所有相关的笔记卡片，并自动生成一张带有逻辑关联的可视化画布。',
      description: 'Build a visual board from notes matching a topic',
      descriptionZh: '输入特定话题自动抓取卡片构建可视化白板'
    }
  ],
  canvas: [
    {
      id: 'arrange-layout',
      icon: <IconSliders size={15} />,
      label: 'Arrange Layout',
      labelZh: '整理画布布局',
      prompt: 'Auto-arrange and optimize the layout of all cards on my current canvas so the structure is clear and readable.',
      promptZh: '请帮我使用 AI 智能排版算法或图拓扑排版，自动重排和优化我当前画布上所有卡片的位置，使整个画布结构清晰美观。',
      description: 'Auto-layout and tidy all cards on the current canvas',
      descriptionZh: '自动对当前画布中的所有卡片进行美化排版'
    },
    {
      id: 'canvas-connections',
      icon: <IconLink size={15} />,
      label: 'Suggest Canvas Links',
      labelZh: '建议潜在连接',
      prompt: 'Scan every card on my current canvas, find hidden semantic relationships, and suggest links with relationship types.',
      promptZh: '扫描当前画布上的所有卡片，寻找隐藏在其内容中的语义关联，并为我建议可以建立的连线与关联性质。',
      description: 'Recommend new links between notes on this canvas',
      descriptionZh: '扫描当前画布笔记并推荐可连接的线条'
    },
    {
      id: 'canvas-health',
      icon: <IconChart size={15} />,
      label: 'Diagnose Canvas',
      labelZh: '诊断画布健康',
      prompt: 'Run a structural health check on my current canvas: orphan nodes, broken links, and cards with no relationships. Give concrete fix suggestions.',
      promptZh: '对当前画布进行结构健康诊断，扫描所有孤立节点、失效连接以及未建立关系的卡片，提供具体的优化修复建议。',
      description: 'Find orphan nodes and broken links on this canvas',
      descriptionZh: '分析当前画布的孤岛节点与失效链接情况'
    }
  ],
  note: [
    {
      id: 'recommend-links',
      icon: <IconSparkle size={15} />,
      label: 'Recommend Links',
      labelZh: '关联内容推荐',
      prompt: 'Based on the note I have open, recommend 3–5 other notes in my vault that would connect well, and explain why each link makes sense.',
      promptZh: '基于当前打开的这篇笔记内容，在我的整个知识库中推荐 3-5 篇最适合与其建立关联的其他笔记，并详细解释关联的依据。',
      description: 'Find notes that pair well with the one you are editing',
      descriptionZh: '为当前笔记寻找能产生碰撞的其他卡片进行关联'
    },
    {
      id: 'note-history',
      icon: <IconTimeline size={15} />,
      label: 'Analyze Evolution',
      labelZh: '时态演进对比',
      prompt: 'Compare how the topic of my open note evolved across past versions and summarize how my thinking changed over time.',
      promptZh: '请对比我当前打开笔记的主题在过去的历史时间版本中的内容变化与观点演进，分析我的认知经历了怎样的变迁。',
      description: 'Track how this note’s ideas changed across versions',
      descriptionZh: '对比并解读当前笔记的历史版本与看法变化'
    },
    {
      id: 'contradiction-check',
      icon: <IconContradicted size={15} />,
      label: 'Check Contradictions',
      labelZh: '知识矛盾检查',
      prompt: 'Check whether claims in my open note contradict other notes in my vault. Point out each conflict clearly.',
      promptZh: '检查我当前这篇笔记中的观点或论据，是否与我笔记库中已有的其他笔记观点存在矛盾或冲突，并清晰地指出冲突点。',
      description: 'Spot conflicts between this note and the rest of the vault',
      descriptionZh: '检查当前笔记是否与库中其他卡片产生冲突'
    }
  ],
  calendar: [
    {
      id: 'weekly-review',
      icon: <IconClipboard size={15} />,
      label: 'Weekly Review',
      labelZh: '周度知识回顾',
      prompt: 'Scan all notes created or edited in the last 7 days, summarize my learning threads, and produce a structured weekly review.',
      promptZh: '请帮我扫描本周（最近 7 天）新增或修改的所有笔记卡片，梳理我的学习脉络，并自动生成一份结构化的周度知识总结报告。',
      description: 'Summarize this week’s notes into a review report',
      descriptionZh: '扫描本周创作，自动梳理脉络并生成总结报告'
    },
    {
      id: 'note-trends',
      icon: <IconChart size={15} />,
      label: 'Creation Trends',
      labelZh: '笔记创作趋势',
      prompt: 'Using my calendar history, analyze recent note frequency and themes. Summarize shifting focus areas and blind spots.',
      promptZh: '结合日历历史分析我近期笔记的创作频次和主题偏好，总结我最近主要的思考领域、知识重心的演变以及盲区。',
      description: 'See how your writing themes shifted over time',
      descriptionZh: '根据日历记录分析我最近的思考领域变迁'
    }
  ],
  generic: [
    {
      id: 'synthesize-topic',
      icon: <IconEdit size={15} />,
      label: 'Topic Summary',
      labelZh: '主题综述生成',
      prompt: 'Search my vault for notes related to “[enter a topic, e.g. AI safety]” and synthesize a structured MOC-style topic overview.',
      promptZh: '请在我的整个笔记库中搜索与 “在此输入主题（如：AI 安全）” 相关的笔记，帮我汇总并生成一份结构化的 MOC（内容地图）主题综述。',
      description: 'Search and merge notes on a topic into a structured MOC',
      descriptionZh: '搜索并整合特定主题的所有笔记，生成结构化 MOC'
    },
    {
      id: 'vault-diagnose',
      icon: <IconSearch size={15} />,
      label: 'Vault Diagnosis',
      labelZh: '全库盲区诊断',
      prompt: 'Run a structural blind-spot scan of my entire vault: orphan cards, redundant topics, MOC consolidation opportunities, and an immediate action plan.',
      promptZh: '对我的整个知识库进行结构性盲区扫描，列出孤立卡片、冗余话题及潜在的 MOC 整合机会，并给出一份即时行动计划。',
      description: 'Scan the vault for orphans, links, and action items',
      descriptionZh: '对整个知识库进行盲区扫描、链接诊断及行动建议'
    }
  ]
};

export function SmartChat() {
  const { state, toggleChat, clearPendingAttachments, clearPendingChatPrompt, showToast, setView, setCurrentFile } = useApp();
  const currentView = state.view;
  const viewTemplates = WORKFLOW_TEMPLATES[currentView] || [];
  const activeTemplates = [...viewTemplates, ...WORKFLOW_TEMPLATES.generic].slice(0, 4);

  const stateRef = useRef(state);
  useEffect(() => {
    stateRef.current = state;
  }, [state]);
  const { llmConfig } = state;
  const [messages, setMessages] = useState<Message[]>([]);
  const [input, setInput] = useState('');
  const [isLoading, setIsLoading] = useState(false);
  const [mode, setMode] = useState<'rag' | 'agent'>('agent');
  const [searchMode, setSearchMode] = useState<SearchMode>(state.searchMode);
  const [showTyping, setShowTyping] = useState(false);
  const [expandedToolCalls, setExpandedToolCalls] = useState<Set<string>>(new Set());
  const [attachedNotes, setAttachedNotes] = useState<{ name: string; path: string; source?: 'canvas' | 'manual' }[]>([]);
  const [ragProgress, setRagProgress] = useState<string | null>(null);
  /** 上下文水位 + 缓存复用率，累计到当前会话。
   *
   *  `promptTokens` 只记最近一轮真正送进模型的 prompt（input + cache_read +
   *  cache_write），因为"上下文占了多少"问的是窗口，而 output 不占下一轮的窗口。
   *  命中率按整个会话的 prompt 加权：单轮数字会被一次冷启动整轮带偏，而用户想
   *  知道的是"这个会话的缓存到底有没有在生效"。 */
  const [usage, setUsage] = useState<{ promptTokens: number; cacheReadSum: number; promptSum: number } | null>(null);
  const [usageOpen, setUsageOpen] = useState(false);
  const [overheadEstimate, setOverheadEstimate] = useState<AgentContextEstimate | null>(null);
  const usageRef = useRef<HTMLDivElement>(null);

  const [modeDropdownOpen, setModeDropdownOpen] = useState(false);
  const modeDropdownRef = useRef<HTMLDivElement>(null);

  const [webSearch, setWebSearch] = useState(false);
  const messagesEndRef = useRef<HTMLDivElement>(null);
  /** True while the viewport is parked at the bottom and should follow new output. */
  const stickToBottomRef = useRef(true);
  const [showScrollToBottom, setShowScrollToBottom] = useState(false);
  const inputRef = useRef<HTMLTextAreaElement>(null);
  const abortControllerRef = useRef<AbortController | null>(null);
  const timelineIndexRef = useRef(0);
  const answerSourceRef = useRef<string | undefined>(undefined);
  /** After clear_text, next text_delta stream is the final answer (synthesis), not trace narration. */
  const answerStreamAfterClearRef = useRef(false);
  /** Lifecycle Generation: id of the run we're currently rendering. Events
   *  stamped with any other run id are discarded (see the `agent-event` listener). */
  const currentRunIdRef = useRef('');
  /** Session that owns the turn currently in flight.
   *
   *  The `llm-stream-chunk` listener is registered once (deps `[]`), so the
   *  `sess` object it closed over — and therefore `sess.sessionId` — is frozen
   *  at first render. Reading it when the stream finishes persisted the reply
   *  under the session that happened to be active at mount, not the one the
   *  user actually sent from. Stamping the owner here at send time and reading
   *  it back on `done` is the same request-token trick as `currentRunIdRef`
   *  above and `loadTokenRef` in MarkdownViewer. */
  const streamSessionIdRef = useRef('');

  // Export Modal states
  const [exportModalOpen, setExportModalOpen] = useState(false);
  const [exportSessionId, setExportSessionId] = useState<string | null>(null);
  const [exportFormat, setExportFormat] = useState<'markdown' | 'json'>('markdown');
  const [exportSuccessPath, setExportSuccessPath] = useState<string | null>(null);
  const [exportIsRunning, setExportIsRunning] = useState(false);

  const [showKnowledgePanel, setShowKnowledgePanel] = useState(false);
  const [knowledgeContext, setKnowledgeContext] = useState<ContextPackageSummary | null>(null);
  const [knowledgeRunId, setKnowledgeRunId] = useState<string | null>(null);

  const deskAsideRef = useRef<HTMLElement>(null);
  const [isWideDesk, setIsWideDesk] = useState(false);

  useEffect(() => {
    const el = deskAsideRef.current;
    if (!el || typeof ResizeObserver === 'undefined') return;
    const observer = new ResizeObserver((entries) => {
      for (const entry of entries) {
        setIsWideDesk(entry.contentRect.width >= 480);
      }
    });
    observer.observe(el);
    return () => observer.disconnect();
  }, []);

  const isZh = (state.lang || 'zh') === 'zh';

  /**
   * 打开一条召回内容的来源笔记。
   *
   * `locator` 的形状是 `<file_path>#chunk:<id>`，或者对核心记忆是
   * `.zettelagent/memory.md` 这种 vault 相对路径。这里只用文件那一段：**编辑器目前
   * 没有行级/块级定位能力**，所以不假装能跳到段落，`#` 后面的部分被丢掉，只把文件
   * 打开。等编辑器有了定位入口再把它接上，而不是现在给一个跳不准的按钮。
   */
  const openLocator = useCallback((locator: string) => {
    const path = locator.split('#')[0].trim();
    if (!path) return;
    const isAbsolute = /^[a-zA-Z]:[/\\]/.test(path) || path.startsWith('/') || path.startsWith('\\\\');
    const full = isAbsolute
      ? path
      : state.vaultPath
        ? `${state.vaultPath.replace(/[/\\]$/, '')}/${path}`
        : null;
    if (!full) {
      showToast(isZh ? '没有打开 vault，无法定位这条来源' : 'No vault is open, so this source cannot be located');
      return;
    }
    setCurrentFile(full);
    setView('note');
  }, [state.vaultPath, isZh, setCurrentFile, setView, showToast]);

  // Session management (extracted hook)
  const sess = useChatSessions(state.vaultPath);

  // 换会话就换一份上下文：水位和命中率跟着会话走，不能把上一条会话的读数留在
  // 输入框上，那会让人以为新会话已经占了半个窗口。
  useEffect(() => {
    setUsage(null);
    setUsageOpen(false);
    setOverheadEstimate(null);
  }, [sess.sessionId]);

  // 点面板外面就收起来（面板浮在输入框上方，挡住内容时得能一键让它走）。
  useEffect(() => {
    if (!usageOpen) return;
    const onDown = (ev: MouseEvent) => {
      if (!usageRef.current?.contains(ev.target as Node)) setUsageOpen(false);
    };
    document.addEventListener('mousedown', onDown);
    return () => document.removeEventListener('mousedown', onDown);
  }, [usageOpen]);

  // 点 Composer 模式下拉菜单外面关闭
  useEffect(() => {
    if (!modeDropdownOpen) return;
    const onDown = (ev: MouseEvent) => {
      if (!modeDropdownRef.current?.contains(ev.target as Node)) {
        setModeDropdownOpen(false);
      }
    };
    document.addEventListener('mousedown', onDown);
    return () => document.removeEventListener('mousedown', onDown);
  }, [modeDropdownOpen]);

  /** 粗估 token：CJK 按 1.8、其余按 0.25 折算，与输入框的预估提示同一把尺。 */
  const estimateTokens = useCallback((text: string) => Math.ceil(
    Array.from(text).reduce((acc, ch) => acc + (ch.charCodeAt(0) > 127 ? 1.8 : 0.25), 0)
  ), []);

  /**
   * 后端粗算的固定开销（系统提示 + 默认工具 schema）。消息正文另算，二者相加才是
   * 下一轮真正会送进模型的量级。失败时退回本地正文估算，面板上仍标 `~`。
   */
  useEffect(() => {
    let cancelled = false;
    const payload = {
      messages: messages.map(m => ({ role: m.role, content: m.content || '' })),
      methodology: state.methodology,
      vaultPath: state.vaultPath || undefined,
    };
    estimateAgentContextTokens(payload)
      .then((est) => {
        if (!cancelled) setOverheadEstimate(est);
      })
      .catch(() => {
        // 估算失败不挡聊天；chip 退回纯消息文本估算。
        if (!cancelled) setOverheadEstimate(null);
      });
    return () => { cancelled = true; };
  }, [messages, state.methodology, state.vaultPath]);

  /**
   * 上下文容量读数。
   *
   * 常驻显示，因为"还能再说多少"是发送前的决策信息——只有在某一轮结算完才出现的
   * 指示器，恰好在你需要它的时候不在。所以分两种状态，而且**明确标出来是哪一种**：
   *
   * - `measured`：后端 `token_usage` 的真实计数（input + cache_read + cache_write）。
   * - 估算：本会话还没结算过，就按「对话 + 系统提示 + 默认工具定义」粗估，前面带 `~`。
   *
   * 窗口未知（模型没配 contextWindow）时只报绝对用量，不编一个分母出来。
   */
  const contextMeter = useMemo(() => {
    const limit = llmConfig.contextWindow || 0;
    const measured = usage && usage.promptTokens > 0 ? usage.promptTokens : null;
    const fallbackMessages = messages.reduce((acc, m) => acc + estimateTokens(m.content || ''), 0);
    const used = measured ?? (overheadEstimate?.total ?? fallbackMessages);
    return {
      used,
      measured: measured !== null,
      window: limit,
      ratio: limit > 0 ? Math.min(used / limit, 1) : null,
      hit: usage && usage.promptSum > 0 ? usage.cacheReadSum / usage.promptSum : null,
      system: overheadEstimate?.system ?? null,
      tools: overheadEstimate?.tools ?? null,
      messagesPart: overheadEstimate?.messages ?? fallbackMessages,
    };
  }, [usage, messages, llmConfig.contextWindow, estimateTokens, overheadEstimate]);


  /** 统一以 k (千) / M (百万) 为单位，符合 LLM Token 国际通用量级标准 */
  const formatTokens = useCallback((n: number) => {
    if (n >= 1_000_000) {
      return `${(n / 1_000_000).toFixed(1)}M`;
    }
    if (n >= 1_000) {
      return `${(n / 1_000).toFixed(1)}k`;
    }
    return String(n);
  }, []);

  // Load sessions on mount
  useEffect(() => { sess.refreshSessions(); }, []);

  // Consume pending attachments from context (sent by Sidebar)
  useEffect(() => {
    if (state.pendingAttachments.length > 0) {
      setAttachedNotes(prev => {
        const newOnes = state.pendingAttachments.filter(
          pa => !prev.some(p => p.path === pa.path)
        );
        return [...prev, ...newOnes];
      });
      clearPendingAttachments();
      inputRef.current?.focus();
    }
  }, [state.pendingAttachments, clearPendingAttachments]);

  // Consume pending chat prompt from context (sent by Canvas discuss button)
  useEffect(() => {
    if (state.pendingChatPrompt) {
      setInput(state.pendingChatPrompt);
      clearPendingChatPrompt();
      setTimeout(() => {
        if (inputRef.current) {
          inputRef.current.focus();
          inputRef.current.style.height = 'auto';
          inputRef.current.style.height = Math.min(inputRef.current.scrollHeight, 150) + 'px';
        }
      }, 100);
    }
  }, [state.pendingChatPrompt, clearPendingChatPrompt]);

  // Wrap load session to also set messages and restore session mode
  const handleLoadSession = useCallback(async (sid: string) => {
    const loaded = await sess.handleLoadSession(sid);
    setMessages(loaded);
    const sessionMeta = sess.sessions.find(s => s.id === sid);
    if (sessionMeta?.mode === 'agent' || sessionMeta?.mode === 'rag') {
      setMode(sessionMeta.mode);
    }
  }, [sess]);

  // Wrap delete to also clear messages.
  // Guard: the session receiving an in-flight AI reply cannot be deleted (Cursor-style lock).
  const handleDeleteSession = useCallback(async (sid: string) => {
    if (isLoading && sid === sess.sessionId) {
      showToast(t('chat.cannotDeleteWhileStreaming' as any), 'info');
      return;
    }
    const newId = await sess.handleDeleteSession(sid, sess.sessionId);
    if (newId) setMessages([]);
  }, [sess, isLoading, showToast]);

  // Wrap new session to also clear messages
  const handleNewSession = useCallback(() => {
    sess.handleNewSession();
    setMessages([]);
    setInput('');
    setAttachedNotes([]);
    setRagProgress(null);
    setExpandedToolCalls(new Set());
  }, [sess]);

  /** Switch Agent/RAG — always starts a fresh chat session (Cursor-style). */
  const handleModeChange = useCallback((nextMode: 'agent' | 'rag') => {
    if (nextMode === mode || isLoading) return;
    handleNewSession();
    setMode(nextMode);
    inputRef.current?.focus();
  }, [mode, isLoading, handleNewSession]);

  // Save a message to the database (including full agent trace for history restore)
  const persistMessage = useCallback((msg: Message, sid: string) => {
    saveChatMessage(
      msg.id, sid, msg.role, msg.content,
      msg.sources ? JSON.stringify(msg.sources) : undefined,
      msg.toolCalls ? JSON.stringify(msg.toolCalls) : undefined,
      msg.thinkingContent || undefined,
      msg.agentTimeline && msg.agentTimeline.length > 0 ? JSON.stringify(msg.agentTimeline) : undefined,
      msg.agentPlanSteps && msg.agentPlanSteps.length > 0 ? JSON.stringify(msg.agentPlanSteps) : undefined,
    ).catch(e => console.error('Failed to persist message:', e));
  }, []);

  useEffect(() => {
    // Only chase the bottom while the user is actually parked there. Once they
    // scroll up to read history, streaming output must stop yanking the
    // viewport down — `stickToBottomRef` is flipped by the scroll handler.
    if (!stickToBottomRef.current) return;
    messagesEndRef.current?.scrollIntoView({ behavior: 'auto' });
  }, [messages, showTyping]);

  /** Distance from the bottom, in px, below which we consider the view "parked". */
  const STICK_THRESHOLD_PX = 120;

  const handleMessagesScroll = useCallback((e: React.UIEvent<HTMLDivElement>) => {
    const el = e.currentTarget;
    const distanceFromBottom = el.scrollHeight - el.scrollTop - el.clientHeight;
    const atBottom = distanceFromBottom <= STICK_THRESHOLD_PX;
    stickToBottomRef.current = atBottom;
    // Only re-render when the button's visibility actually changes.
    setShowScrollToBottom((prev) => (prev === !atBottom ? prev : !atBottom));
  }, []);

  const scrollToBottom = useCallback(() => {
    stickToBottomRef.current = true;
    setShowScrollToBottom(false);
    messagesEndRef.current?.scrollIntoView({ behavior: 'smooth' });
  }, []);

  const toggleToolCallExpand = useCallback((id: string) => {
    setExpandedToolCalls(prev => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  }, []);

  // Listen for streaming chunks (chat/RAG mode)
  useEffect(() => {
    const unlisten = listen<{ content: string; done: boolean }>('llm-stream-chunk', (event) => {
      const { content, done } = event.payload;
      setShowTyping(false);
      // Only clear RAG progress when actual content arrives (not empty first chunk)
      if (content) setRagProgress(null);

      if (content) {
        setMessages((prev) => {
          const last = prev[prev.length - 1];
          if (last && last.streaming) {
            return [...prev.slice(0, -1), { ...last, content: last.content + content, streaming: !done }];
          }
          return prev;
        });
      }

      if (done) {
        setMessages((prev) => {
          const last = prev[prev.length - 1];
          if (last && last.streaming) {
            const finalMsg = { ...last, streaming: false };
            // Persist under the session that OWNED this stream, captured at
            // send time — not `sess.sessionId`, which this once-registered
            // listener froze at first render. Guards against the reply landing
            // in whatever session the user switched to mid-stream.
            persistMessage(finalMsg, streamSessionIdRef.current || sess.sessionId);
            sess.refreshSessions();
            return [...prev.slice(0, -1), finalMsg];
          }
          return prev;
        });
        setIsLoading(false);
      }
    });

    return () => { unlisten.then((fn) => fn()); };
  }, []);

  // Listen for RAG sources
  useEffect(() => {
    const unlisten = listen<{ sources: SearchResult[] }>('rag-sources', (event) => {
      const { sources } = event.payload;
      setMessages((prev) => {
        const last = prev[prev.length - 1];
        if (last && last.role === 'assistant') {
          return [...prev.slice(0, -1), { ...last, sources }];
        }
        return prev;
      });
    });

    return () => { unlisten.then((fn) => fn()); };
  }, []);

  // Listen for RAG progress events
  useEffect(() => {
    const unlisten = listen<{ stage: string }>('rag-progress', (event) => {
      setRagProgress(event.payload.stage);
    });

    return () => { unlisten.then((fn) => fn()); };
  }, []);

  // 主动提醒 / proactive nudges from the scheduler's knowledge pass.
  //
  // 后端已经过了四道闸门（总开关 / 免打扰 / 每日上限 / 最小间隔）并记下了
  // `last_notified_at_ms`，所以这里不再做二次判断——重复判断只会让"为什么没提醒"
  // 变得无法解释。事件到了就说一次，说完就算数。
  //
  // 刻意不自动弹开知识面板：用户正在打字的时候抢走版面是另一种打扰。承诺本身留在
  // 收件箱里（Tasks 页），错过这条 toast 不会丢东西。
  useEffect(() => {
    const unlisten = listen<{ items: TaskCommitment[] }>('proactive-nudge', (event) => {
      const items = event.payload?.items ?? [];
      if (items.length === 0) return;
      const first = items[0].title;
      const message = items.length === 1
        ? first
        : `${first} (+${items.length - 1})`;
      showToast(message, 'info');
    });

    return () => { unlisten.then((fn) => fn()); };
  }, [showToast]);

  // Listen for Agent events (tool_call_detected, tool_start, tool_result, done)
  useEffect(() => {
    const unlisten = listen<AgentEvent>('agent-event', (event) => {
      const e = event.payload;

      // ── Lifecycle Generation gate ────────────────────────────────
      // The backend stamps every event with the run id that produced it.
      // `run_started` establishes the current run; anything arriving with a
      // different id belongs to a superseded turn (crash, restart, rapid
      // re-submit) and must not touch this conversation's state.
      if (e.type === 'run_started') {
        currentRunIdRef.current = e.run_id || '';
        return;
      }
      if (e.run_id && currentRunIdRef.current && e.run_id !== currentRunIdRef.current) {
        return; // stale run — drop silently
      }

      switch (e.type) {
        case 'phase':
          // Explicit lifecycle phase. Rendered as a transient stage line so a
          // stalled agent always shows *where* it is stalled.
          setMessages(prev => {
            const last = prev[prev.length - 1];
            if (last?.role !== 'assistant' || last.streaming === false) return prev;
            const label = e.label || e.phase || '';
            if (!label) return prev;
            const timeline = (last.agentTimeline || []).filter(t => !(t.type === 'thought' && t.isStage));
            const entry: TimelineEntry = {
              type: 'thought',
              content: label,
              index: timelineIndexRef.current++,
              isStage: true,
            };
            return [...prev.slice(0, -1), { ...last, agentTimeline: [...timeline, entry] }];
          });
          break;
        case 'thinking':
          setShowTyping(false);
          setMessages(prev => {
            const last = prev[prev.length - 1];
            if (last?.role === 'assistant') {
              if (last.streaming === false) return prev;
              const delta = (e.message || '');
              if (!delta) return prev;
              const hasTools = !!(last.toolCalls && last.toolCalls.length > 0);
              // Agent mode: pre-tool narration → trace only. Non-agent / synthesis → answer bubble.
              if (!hasTools && !last.isAgentStep && !isOrchestrationNoise(delta)) {
                const timeline = (last.agentTimeline || []).filter(
                  (t) => !(t.type === 'thought' && t.isStage),
                );
                return [...prev.slice(0, -1), {
                  ...last,
                  content: last.content + delta,
                  answerStreaming: true,
                  agentTimeline: timeline.length ? timeline : undefined,
                }];
              }
              const timeline = [...(last.agentTimeline || [])];
              // Orchestration nudges (plan_guard / budget / stagnation / suppress_todo_write)
              // are surfaced as a dedicated system_note entry instead of being dropped, so the
              // user can see WHY the model was redirected. They never merge with model thoughts.
              if (isOrchestrationNoise(delta)) {
                const note: TimelineEntry = { type: 'system_note', content: delta.trim(), index: timelineIndexRef.current++ };
                return [...prev.slice(0, -1), { ...last, agentTimeline: [...timeline, note] }];
              }
              const lastEntry = timeline[timeline.length - 1];
              // Never merge into a stage status line — it is orchestration UI, not model thinking.
              if (lastEntry?.type === 'thought' && !lastEntry.isStage) {
                const updated: TimelineEntry = {
                  ...lastEntry,
                  content: stripRecoveryEcho((lastEntry.content || '') + delta),
                };
                if (!updated.content?.trim()) return prev;
                timeline[timeline.length - 1] = updated;
                return [...prev.slice(0, -1), {
                  ...last,
                  agentTimeline: timeline,
                }];
              }
              const entry: TimelineEntry = { type: 'thought', content: stripRecoveryEcho(delta), index: timelineIndexRef.current++ };
              if (!entry.content?.trim()) return prev;
              return [...prev.slice(0, -1), {
                ...last,
                agentTimeline: [...timeline, entry],
              }];
            }
            return prev;
          });
          break;
        case 'plan_update': {
          // Live plan from the model's todo_write tool call (Cursor-style checklist).
          const steps = e.steps || [];
          setMessages(prev => {
            const last = prev[prev.length - 1];
            if (last?.role === 'assistant' && last.streaming !== false) {
              return [...prev.slice(0, -1), { ...last, agentPlanSteps: steps }];
            }
            return prev;
          });
          break;
        }
        case 'context_package_ready': {
          // The compiled ContextPackage for this turn, feeding the Context
          // Inspector. Carries no bodies — only titles, locators, scores, why
          // and warnings (IPC/log hygiene lives in `inspector_summary()`).
          //
          // Additive: an older frontend that does not know this case simply
          // falls through to `default` and the turn is unaffected.
          if (e.package) {
            setKnowledgeContext(e.package as ContextPackageSummary);
            setKnowledgeRunId(e.run_id || null);
          }
          break;
        }
        case 'stage': {
          // Pre-execution stage feedback: routing / loading_tools / planning.
          setMessages(prev => {
            const last = prev[prev.length - 1];
            if (last?.role !== 'assistant' || last.streaming === false) return prev;
            const STAGE_ZH: Record<string, string> = {
              routing: '正在路由到合适的 Agent…',
              loading_tools: '正在加载工具与构建 Agent…',
              planning: '正在规划与执行…',
              executing: '正在执行…',
            };
            const STAGE_EN: Record<string, string> = {
              routing: 'Routing request to the right agent…',
              loading_tools: 'Loading tools & building agent…',
              planning: 'Planning & executing…',
              executing: 'Executing…',
            };
            const isZh = (e.message || '').match(/[\u4e00-\u9fff]/);
            const label = isZh
              ? (STAGE_ZH[e.stage || ''] || e.message || '')
              : (STAGE_EN[e.stage || ''] || e.message || '');
            // Replace any prior stage line to avoid stacking. Stage entries are
            // identified by the isStage flag (no emoji-prefix regex).
            const entry: TimelineEntry = { type: 'thought', content: label, index: timelineIndexRef.current++, isStage: true };
            return [...prev.slice(0, -1), {
              ...last,
              agentTimeline: [...(last.agentTimeline || []).filter(t => !(t.type === 'thought' && t.isStage)), entry],
            }];
          });
          break;
        }
        case 'intent_classified': {
          // Intent classification trace — show which layer classified the query
          setMessages(prev => {
            const last = prev[prev.length - 1];
            if (last?.role !== 'assistant' || last.streaming === false) return prev;
            const layer = e.layer || 'L1';
            const confidence = e.confidence ?? 0;
            const intentName = e.intent_name || e.intent || 'unknown';
            const isZh = (e.intent_name || '').match(/[\u4e00-\u9fff]/);
            // Format: "意图识别: {intent_name} (via {layer}, {confidence}%)"
            const confidencePct = Math.round(confidence * 100);
            const label = isZh
              ? `识别为：${intentName}（via ${layer}，${confidencePct}%）`
              : `Intent: ${intentName} (via ${layer}, ${confidencePct}%)`;
            const entry: TimelineEntry = {
              type: 'thought',
              content: label,
              index: timelineIndexRef.current++,
              isStage: true, // Stage-like: gets replaced by subsequent stages
            };
            // Replace any prior intent_classified entry to avoid stacking
            return [...prev.slice(0, -1), {
              ...last,
              agentTimeline: [...(last.agentTimeline || []).filter(t => !(t.type === 'thought' && t.isStage)), entry],
            }];
          });
          break;
        }
        case 'capability_expanded': {
          // Domain-aware tool surface expansion — inform user why extra knowledge tools were loaded
          setMessages(prev => {
            const last = prev[prev.length - 1];
            if (last?.role !== 'assistant' || last.streaming === false) return prev;
            const toolCount = e.tools?.length ?? 0;
            const isZh = getLang() === 'zh';
            const label = e.message || (isZh
              ? `已为本次任务加载图谱与知识能力（+${toolCount} 工具）`
              : `Loaded graph and knowledge capabilities (+${toolCount} tools)`);
            const entry: TimelineEntry = {
              type: 'system_note',
              content: label,
              index: timelineIndexRef.current++,
            };
            return [...prev.slice(0, -1), {
              ...last,
              agentTimeline: [...(last.agentTimeline || []), entry],
            }];
          });
          break;
        }
        case 'tool_call_detected':
          setMessages(prev => {
            const last = prev[prev.length - 1];
            if (last?.role === 'assistant') {
              if (last.streaming === false) return prev;
              const existing = last.toolCalls || [];
              if (existing.some(tc => tc.id === e.tool_call_id)) return prev;
              const newTc = {
                id: e.tool_call_id!,
                name: e.name!,
                arguments: '{}',
                status: 'pending' as const,
              };
              const entry: TimelineEntry = { type: 'tool_call', toolCall: newTc, index: timelineIndexRef.current++ };
              return [...prev.slice(0, -1), {
                ...last,
                toolCalls: [...existing, newTc],
                agentTimeline: [...(last.agentTimeline || []), entry],
              }];
            }
            return prev;
          });
          break;
        case 'tool_start':
          answerStreamAfterClearRef.current = false;
          setMessages(prev => {
            const last = prev[prev.length - 1];
            if (last?.role === 'assistant') {
              if (last.streaming === false) return prev;
              const existing = last.toolCalls || [];
              const existingIdx = existing.findIndex(tc => tc.id === e.tool_call_id);
              let updatedTc: typeof existing[number];

              // When first tool fires, move any bubble content to timeline as narration
              // This prevents duplication when synthesis later writes to the bubble
              const isFirstTool = existing.length === 0 && existingIdx < 0;
              let updatedTimeline = last.agentTimeline || [];
              let clearedContent = last.content;
              if (isFirstTool && last.content && last.content.trim()) {
                updatedTimeline = [...updatedTimeline, {
                  type: 'thought',
                  content: last.content.trim(),
                  index: timelineIndexRef.current++,
                }];
                clearedContent = '';
              }

              if (existingIdx >= 0) {
                const updated = [...existing];
                updated[existingIdx] = {
                  ...updated[existingIdx],
                  arguments: e.arguments || updated[existingIdx].arguments,
                  status: 'running' as const,
                  startTime: new Date(),
                };
                updatedTc = updated[existingIdx];
                updatedTimeline = updatedTimeline.map(te =>
                  te.type === 'tool_call' && te.toolCall?.id === e.tool_call_id
                    ? { ...te, toolCall: updatedTc }
                    : te
                );
                return [...prev.slice(0, -1), {
                  ...last,
                  toolCalls: updated,
                  agentTimeline: updatedTimeline,
                  answerStreaming: false,
                  content: clearedContent,
                }];
              }
              updatedTc = {
                id: e.tool_call_id!,
                name: e.name!,
                arguments: e.arguments || '{}',
                status: 'running' as const,
                startTime: new Date(),
              };
              const entry: TimelineEntry = { type: 'tool_call', toolCall: updatedTc, index: timelineIndexRef.current++ };
              return [...prev.slice(0, -1), {
                ...last,
                toolCalls: [...existing, updatedTc],
                agentTimeline: [...updatedTimeline, entry],
                answerStreaming: false,
                content: clearedContent,
              }];
            }
            return prev;
          });
          break;
        case 'tool_progress':
          // Streaming progress: update the tool card with a stage label + optional preview.
          // This makes long-running tools (fetch_web_content, generate_structure_note, etc.)
          // feel alive instead of showing a silent spinner.
          setMessages(prev => {
            const last = prev[prev.length - 1];
            if (last?.role === 'assistant') {
              if (last.streaming === false) return prev;
              const tcList = last.toolCalls || [];
              const updatedToolCalls = tcList.map(tc =>
                tc.id === e.tool_call_id
                  ? { ...tc, progressStage: e.stage || '', progressPreview: e.preview }
                  : tc
              );
              const updatedTimeline: TimelineEntry[] = (last.agentTimeline || []).map(te =>
                te.type === 'tool_call' && te.toolCall && te.toolCall.id === e.tool_call_id
                  ? { ...te, toolCall: { ...te.toolCall, progressStage: e.stage || '', progressPreview: e.preview } }
                  : te
              );
              return [...prev.slice(0, -1), {
                ...last,
                toolCalls: updatedToolCalls,
                agentTimeline: updatedTimeline,
              }];
            }
            return prev;
          });
          break;
        case 'tool_blocked':
        case 'tool_risk_notice':
        case 'tool_redacted': {
          // Tool hook events — patch hook metadata onto the matching tool card.
          // `tool_blocked` marks the call denied (a ToolResult with the reason
          // still follows, so the card never spins forever).
          const patch: Partial<ToolCallInfo> =
            e.type === 'tool_blocked'
              ? { blocked: true, riskReason: e.reason || '', status: 'denied' as const }
              : e.type === 'tool_risk_notice'
                ? { riskReason: e.reason || '' }
                : { redactions: e.redactions || 0 };
          setMessages(prev => {
            const last = prev[prev.length - 1];
            if (last?.role !== 'assistant' || last.streaming === false) return prev;
            const updatedToolCalls = (last.toolCalls || []).map(tc =>
              tc.id === e.tool_call_id ? { ...tc, ...patch } : tc
            );
            const updatedTimeline: TimelineEntry[] = (last.agentTimeline || []).map(te =>
              te.type === 'tool_call' && te.toolCall && te.toolCall.id === e.tool_call_id
                ? { ...te, toolCall: { ...te.toolCall, ...patch } }
                : te
            );
            return [...prev.slice(0, -1), {
              ...last,
              toolCalls: updatedToolCalls,
              agentTimeline: updatedTimeline,
            }];
          });
          break;
        }
        case 'memory_flushed':
          // Context fold flushed key facts to core memory — surface as a system note
          // so the user knows nothing important was silently discarded.
          if ((e.count || 0) > 0) {
            setMessages(prev => {
              const last = prev[prev.length - 1];
              if (last?.role !== 'assistant' || last.streaming === false) return prev;
              const note: TimelineEntry = {
                type: 'system_note',
                content: `Saved ${e.count} item(s) to memory before compressing context`,
                index: timelineIndexRef.current++,
              };
              return [...prev.slice(0, -1), {
                ...last,
                agentTimeline: [...(last.agentTimeline || []), note],
              }];
            });
          }
          break;
        case 'token_usage': {
          // Four-way accounting emitted once at turn end. Rendering it as a
          // system note keeps the surface small — the four disjoint buckets +
          // cache hit rate are the diagnostic signal the user needs.
          const inputT = e.input ?? 0;
          const outputT = e.output ?? 0;
          const cacheR = e.cache_read ?? 0;
          const cacheW = e.cache_write ?? 0;
          const totalT = e.total ?? (inputT + outputT + cacheR + cacheW);
          if (totalT === 0) break;
          const hit = e.cache_hit_rate ?? 0;
          // 上下文水位与命中率进 composer 上的容量指示器：它是"现在还剩多少能
          // 说"的实时状态，属于输入框，而不是某一轮已经结束的轨迹标题。
          const promptT = inputT + cacheR + cacheW;
          setUsage(prev => ({
            promptTokens: promptT,
            cacheReadSum: (prev?.cacheReadSum ?? 0) + cacheR,
            promptSum: (prev?.promptSum ?? 0) + cacheR + inputT,
          }));
          const parts = [
            `in ${inputT.toLocaleString()}`,
            `out ${outputT.toLocaleString()}`,
          ];
          if (cacheR > 0) parts.push(`cache-read ${cacheR.toLocaleString()}`);
          if (cacheW > 0) parts.push(`cache-write ${cacheW.toLocaleString()}`);
          const rateStr = (cacheR + inputT) > 0 ? ` · hit ${(hit * 100).toFixed(0)}%` : '';
          const note: TimelineEntry = {
            type: 'system_note',
            content: `Tokens: ${parts.join(' · ')} · total ${totalT.toLocaleString()}${rateStr}`,
            index: timelineIndexRef.current++,
          };
          setMessages(prev => {
            const last = prev[prev.length - 1];
            if (last?.role !== 'assistant') return prev;
            return [...prev.slice(0, -1), {
              ...last,
              agentTimeline: [...(last.agentTimeline || []), note],
            }];
          });
          break;
        }
        case 'tool_result':
          setMessages(prev => {
            const last = prev[prev.length - 1];
            if (last?.role === 'assistant') {
              if (last.streaming === false) return prev;
              const tcList = last.toolCalls || [];
              const tc = tcList.find(t => t.id === e.tool_call_id);
              if (tc) {
                try {
                   const args = JSON.parse(tc.arguments);
                  let workspacePath = stateRef.current.vaultPath;
                  if (args.workspace) {
                    const ws = args.workspace;
                    const idx = parseInt(ws, 10);
                    if (!isNaN(idx) && stateRef.current.vaultPaths && idx < stateRef.current.vaultPaths.length) {
                      workspacePath = stateRef.current.vaultPaths[idx];
                    } else if (stateRef.current.vaultPaths && stateRef.current.vaultPaths.includes(ws)) {
                      workspacePath = ws;
                    }
                  }
                  if (args.path || args.canvas_path) {
                    const relPath = (args.path || args.canvas_path) as string;
                    const isAbsolute = /^([a-zA-Z]:[\\/]|\/)/.test(relPath);
                    const fullPath = isAbsolute
                      ? relPath.replace(/\\/g, '/')
                      : workspacePath
                        ? workspacePath.replace(/\\/g, '/') + '/' + relPath.replace(/\\/g, '/')
                        : relPath.replace(/\\/g, '/');
                    console.log('[SmartChat] Tool result triggers refresh & reveal for:', fullPath);
                    emitRefreshEvent(fullPath);
                  } else {
                    console.log('[SmartChat] Tool result triggers general refresh');
                    emitRefreshEvent();
                  }
                } catch (err) {
                  console.log('[SmartChat] Tool result triggers general refresh (fallback):', err);
                  emitRefreshEvent();
                }
              } else {
                emitRefreshEvent();
              }

              const updatedToolCalls = tcList.map(tc =>
                tc.id === e.tool_call_id
                  ? {
                      ...tc,
                      result: e.content || '',
                      // A PRE-hook veto keeps its `denied` status; the result event
                      // only carries the refusal reason for the model.
                      status: tc.blocked ? ('denied' as const) : ('done' as const),
                      endTime: new Date(),
                    }
                  : tc
              );
              const doneTc = updatedToolCalls.find(tc => tc.id === e.tool_call_id);
              const updatedTimeline = (last.agentTimeline || []).map(te =>
                te.type === 'tool_call' && te.toolCall?.id === e.tool_call_id
                  ? { ...te, toolCall: doneTc || te.toolCall }
                  : te
              );
              return [...prev.slice(0, -1), {
                ...last,
                toolCalls: updatedToolCalls,
                agentTimeline: updatedTimeline,
              }];
            }
            return prev;
          });
          break;
        case 'text_delta':
          setShowTyping(false);
          setMessages(prev => {
            const last = prev[prev.length - 1];
            if (last?.role === 'assistant') {
              if (last.streaming === false) return prev;
              const delta = e.content || '';
              const isAnswerStream = isAgentAnswerStream(last, answerStreamAfterClearRef.current);
              // Pre-tool narration → timeline only; synthesis / non-agent reply → content only.
              let updatedTimeline = last.agentTimeline;
              if (isAnswerStream && delta && updatedTimeline?.length) {
                // Drop orchestration stage lines once the real answer starts streaming.
                updatedTimeline = updatedTimeline.filter(t => !(t.type === 'thought' && t.isStage));
              }
              if (!isAnswerStream && updatedTimeline && delta) {
                const lastEntry = updatedTimeline[updatedTimeline.length - 1];
                // Never merge into stage status — same rule as the `thinking` handler.
                if (lastEntry?.type === 'thought' && !lastEntry.isStage) {
                  const merged = stripRecoveryEcho((lastEntry.content || '') + delta);
                  if (!merged) {
                    updatedTimeline = updatedTimeline.slice(0, -1);
                  } else {
                    updatedTimeline = [
                      ...updatedTimeline.slice(0, -1),
                      { ...lastEntry, content: merged },
                    ];
                  }
                } else {
                  const stripped = stripRecoveryEcho(delta);
                  if (stripped) {
                    updatedTimeline = [...updatedTimeline, { type: 'thought', content: stripped, index: timelineIndexRef.current++ }];
                  }
                }
              }
              return [...prev.slice(0, -1), {
                ...last,
                content: isAnswerStream ? last.content + delta : last.content,
                streaming: true,
                answerStreaming: isAnswerStream ? true : last.answerStreaming,
                agentTimeline: updatedTimeline,
              }];
            }
            return prev;
          });
          break;
        case 'clear_text': {
          const forAnswer = e.answer_stream === true;
          answerStreamAfterClearRef.current = forAnswer;
          // Reset content buffer; only mark answerStreaming for synthesis/final report pass.
          setMessages(prev => {
            const last = prev[prev.length - 1];
            if (last?.role === 'assistant' && last.streaming) {
              return [...prev.slice(0, -1), {
                ...last,
                content: '',
                answerStreaming: forAnswer,
              }];
            }
            return prev;
          });
          break;
        }
        case 'done':
          if (e.answer_source) {
            answerSourceRef.current = e.answer_source;
          }
          console.log('[SmartChat] Agent done.', e.answer_source ? `source=${e.answer_source}` : '');
          setMessages((prev) => {
            const last = prev[prev.length - 1];
            if (last?.role === 'assistant') {
              const hasTools = !!(last.toolCalls && last.toolCalls.length > 0);
              const agentTimeline = finalizeAgentTimeline(
                last.agentTimeline,
                last.content || '',
                hasTools,
              );
              return [...prev.slice(0, -1), {
                ...last,
                streaming: false,
                answerStreaming: false,
                agentPlanSteps: settlePlanSteps(last.agentPlanSteps),
                agentTimeline,
              }];
            }
            return prev;
          });
          setIsLoading(false);
          setShowTyping(false);
          emitRefreshEvent();
          break;
        case 'role_selected':
          setShowTyping(false);
          // Unified single-agent model: we no longer surface an "Agent activated"
          // badge in the trace (it was legacy multi-agent noise). Keep only the
          // metadata so downstream UI (name/icon) still works if needed.
          setMessages(prev => {
            const last = prev[prev.length - 1];
            if (last?.role === 'assistant' && last.streaming !== false) {
              return [...prev.slice(0, -1), {
                ...last,
                agentId: e.agent_id,
                agentName: e.agent_name,
                agentIcon: e.agent_icon,
              }];
            }
            return prev;
          });
          break;
        case 'pipeline_progress': {
          setMessages(prev => {
            const last = prev[prev.length - 1];
            if (last?.role === 'assistant') {
              if (last.streaming === false) return prev;
              const isZh = document.documentElement.lang === 'zh' || /[\u4e00-\u9fff]/.test(last.content || '');
              const step = e.current_step ?? 0;
              const total = e.total_steps ?? 1;
              const agentName = e.agent_name || 'Agent';
              const label = step === 0
                ? (isZh ? `多 Agent 流水线启动（共 ${total} 步）` : `Multi-agent pipeline (${total} steps)`)
                : (isZh
                  ? `步骤 ${step}/${total}：${agentName}`
                  : `Step ${step}/${total}: ${agentName}`);
              const entry: TimelineEntry = {
                type: 'pipeline',
                content: label,
                index: timelineIndexRef.current++,
                pipelineStep: step,
                pipelineTotal: total,
                pipelineAgent: agentName,
              };
              return [...prev.slice(0, -1), {
                ...last,
                agentTimeline: [...(last.agentTimeline || []), entry],
              }];
            }
            return prev;
          });
          break;
        }
        case 'approval_required':
          // Show approval card in chat with structured diff data
          setMessages(prev => {
            const approvalMsg: Message = {
              id: `approval-${e.approval_id}-${Date.now()}`,
              role: 'assistant',
              content: '',
              streaming: false,
              isApprovalRequest: true,
              approvalId: e.approval_id,
              approvalDescription: e.action_description,
              approvalDiffJson: e.diff_json || '',
              timestamp: new Date(),
            };
            return [...prev, approvalMsg];
          });
          break;
        case 'approval_resolved':
          // 后端通知审批已解决(超时/拒绝)。用户主动点击的情况已由 onApprovalResolved 处理,
          // 这里只处理用户未操作、后端 60s 超时或通道关闭的情况——把卡片变形为状态消息。
          setMessages(prev => prev.map(m => {
            if (m.approvalId !== e.approval_id) return m;
            if (!m.isApprovalRequest) return m;   // 已被 onApprovalResolved 处理过,跳过
            const reasonText = e.reason === 'timeout'
              ? (isZh ? '审批超时(60秒未操作)' : 'Approval timed out')
              : (isZh ? '已拒绝该操作' : 'Rejected');
            return {
              ...m,
              isApprovalRequest: false,
              content: reasonText,
              isError: true,
            };
          }));
          break;
      }
    });
    return () => { unlisten.then(fn => fn()); };
  }, []);

  const handleStop = useCallback(() => {
    // Signal the backend agent loop to stop at the next iteration check.
    // This makes the stop button actually halt tool execution, not just
    // cancel the frontend's await on the invoke promise.
    cancelAgentTurn().catch((e) => console.warn('cancelAgentTurn failed:', e));
    if (abortControllerRef.current) {
      abortControllerRef.current.abort();
      abortControllerRef.current = null;
    }
    setMessages(prev => {
      const last = prev[prev.length - 1];
      if (last?.role === 'assistant' && (last.streaming || last.isAgentStep)) {
        const stoppedContent = last.content || '';
        const stoppedMsg = finalizeAgentTraceOnInterrupt({
          ...last,
          content: stoppedContent + (stoppedContent ? '\n\n' : '') + `[${t('chat.stopGeneration' as any)}]`,
        });
        // Persist the partial response so it survives page reload
        persistMessage(stoppedMsg, sess.sessionId);
        sess.refreshSessions();
        return [...prev.slice(0, -1), stoppedMsg];
      }
      return prev;
    });
    setIsLoading(false);
    setShowTyping(false);
  }, [sess.sessionId]);

  // 解析 Agent 回复中的 [CANVAS_PUSH] 标记，推送结果到画布
  const parseAndDispatchCanvasPush = useCallback((content: string) => {
    const pushRegex = /\[CANVAS_PUSH\]\s*```(?:json)?\s*([\s\S]*?)\s*```\s*\[\/CANVAS_PUSH\]/gi;
    const matches = [...content.matchAll(pushRegex)];

    for (const match of matches) {
      try {
        const jsonStr = match[1].trim();
        const canvasData = JSON.parse(jsonStr);

        // 验证数据结构
        if (canvasData && (canvasData.nodes || canvasData.edges || canvasData.additions)) {
          window.dispatchEvent(new CustomEvent('zettel:canvas-push', {
            detail: {
              source: 'agent',
              data: canvasData,
              timestamp: Date.now(),
            },
          }));
          console.log('[SmartChat] Dispatched canvas push event with', canvasData.nodes?.length || 0, 'nodes');
        }
      } catch (e) {
        console.warn('[SmartChat] Failed to parse CANVAS_PUSH JSON:', e);
      }
    }
  }, []);

  const handleSend = async (
    customPrompt?: string,
    customMode?: 'agent' | 'rag',
    /**
     * Conversation to build `chat_history` from, replacing the render-time
     * `messages` snapshot. Required by regenerate / edit / retry: those flows
     * truncate state first, and React has not re-rendered by the time this
     * runs, so the closure would still hold the discarded turn.
     */
    historyOverride?: Message[],
  ) => {
    const activeMode = customMode || mode;
    const rawInput = customPrompt !== undefined ? customPrompt : input;
    if ((!rawInput.trim() && attachedNotes.length === 0) || isLoading) return;
    // Both modes answer with the model. Stop before the message and a reply
    // placeholder are added, so the draft stays in the box.
    if (!isLlmConfigured(llmConfig)) {
      showToast(t('common.needsModel'), 'info');
      return;
    }

    const noteRefDisplay = attachedNotes.length > 0
      ? attachedNotes.map(n => `@[[${n.name}]]`).join(' ')
      : '';
    const displayContent = rawInput.trim()
      ? (noteRefDisplay ? `${noteRefDisplay}\n${rawInput.trim()}` : rawInput.trim())
      : noteRefDisplay;

    const userMessage: Message = {
      id: Date.now().toString(),
      role: 'user',
      content: displayContent,
      timestamp: new Date(),
    };

    const assistantId = (Date.now() + 1).toString();
    const isZhLang = isZh;
    const assistantPlaceholder: Message = {
      id: assistantId,
      role: 'assistant',
      content: '',
      timestamp: new Date(),
      streaming: true,
      isAgentStep: activeMode === 'agent',
      agentTimeline: activeMode === 'agent' ? initialAgentTimeline(isZhLang) : undefined,
    };

    setMessages((prev) => [...prev, userMessage, assistantPlaceholder]);
    timelineIndexRef.current = activeMode === 'agent' ? 1 : 0;
    answerSourceRef.current = undefined;
    answerStreamAfterClearRef.current = false;
    const userInput = rawInput.trim();
    const noteRefs = [...attachedNotes];
    setInput('');
    setAttachedNotes([]);
    setIsLoading(true);
    setShowTyping(true);

    sess.handleCreateSession(sess.sessionId, userInput.slice(0, 30), activeMode);
    persistMessage(userMessage, sess.sessionId);
    sess.refreshSessions();
    // Stamp the owner of this turn. `handleSend` is re-created every render so
    // `sess.sessionId` is current here; the long-lived `llm-stream-chunk`
    // listener cannot say the same, which is why it reads this ref instead.
    streamSessionIdRef.current = sess.sessionId;

    const controller = new AbortController();
    abortControllerRef.current = controller;

    try {
      if (activeMode === 'rag') {
        const effectiveMode = await resolveRagSearchMode(searchMode);
        setRagProgress(ragNeedsQueryEmbedding(effectiveMode) ? 'embedding' : 'searching');
      }
      const historyMsgs: Array<{role: string; content: string}> = [];
      for (const m of (historyOverride ?? messages)) {
        if (m.streaming || !m.content.trim()) continue;
        // Strip the "[stopped generation]" tag so the AI doesn't continue from where it left off
        const cleanedContent = m.content.replace(/\n*\[.*?已停止生成.*?\]\s*$/, '').replace(/\n*\[.*?stopped.*?\]\s*$/, '').trim();
        if (!cleanedContent) continue;
        historyMsgs.push({ role: m.role, content: cleanedContent });
      }

      const MAX_RECENT = 20;
      const MAX_CHARS_PER_MSG = 2000;
      let recentHistory: Array<{role: string; content: string}>;

      if (historyMsgs.length > MAX_RECENT) {
        const olderMsgs = historyMsgs.slice(0, -MAX_RECENT);
        const olderTopics = olderMsgs
          .filter(m => m.role === 'user')
          .map(m => m.content.slice(0, 80))
          .slice(-5);
        const summaryPrefix = `[Earlier in this conversation, the user discussed: ${olderTopics.join('; ')}. There were ${olderMsgs.length} earlier messages.]`;

        recentHistory = [
          { role: 'system', content: summaryPrefix },
          ...historyMsgs.slice(-MAX_RECENT).map(m => ({
            ...m,
            content: m.content.length > MAX_CHARS_PER_MSG
              ? m.content.slice(0, MAX_CHARS_PER_MSG) + '\n[...truncated]'
              : m.content,
          })),
        ];
      } else {
        recentHistory = historyMsgs.map(m => ({
          ...m,
          content: m.content.length > MAX_CHARS_PER_MSG
            ? m.content.slice(0, MAX_CHARS_PER_MSG) + '\n[...truncated]'
            : m.content,
        }));
      }

      let attachedContext = '';
      if (noteRefs.length > 0) {
        const noteContents: string[] = [];
        for (const note of noteRefs) {
          try {
            const content = await readMarkdownFile(note.path);
            noteContents.push(`--- Note: ${note.name} ---\n${content}\n--- End of ${note.name} ---`);
          } catch (e) {
            noteContents.push(`--- Note: ${note.name} ---\n[Failed to read: ${e}]\n--- End of ${note.name} ---`);
          }
        }
        attachedContext = '\n\nThe user has attached the following note(s) for context:\n\n' + noteContents.join('\n\n');
      }

      if (activeMode === 'agent') {
        const result = await agentChat({
          messages: [
            ...recentHistory,
            { role: 'user', content: userInput },
          ],
          apiUrl: llmConfig.apiUrl,
          apiKey: llmConfig.apiKey || undefined,
          model: llmConfig.model,
          providerId: llmConfig.providerId,
          contextWindow: llmConfig.contextWindow,
          supportsThinking: llmConfig.supportsThinking || undefined,
          vaultPath: state.vaultPath || undefined,
          vaultPaths: state.vaultPaths?.length ? state.vaultPaths : undefined,
          methodology: state.methodology,
          webSearch: webSearch || undefined,
          currentFile: state.currentFile || undefined,
          attachedContext: attachedContext || undefined,
        });

        setShowTyping(false);
        setMessages(prev => {
          const last = prev[prev.length - 1];
            if (last?.role === 'assistant') {
            if (last.streaming === false && last.content?.trim() && !result?.trim()) {
              return prev;
            }
            // `result` is the clean final answer (the agent loop's last iteration
            // content). `last.content` accumulated ALL streamed text — per-iteration
            // narration (CoT) PLUS the final answer. Split them so the chain-of-thought
            // and the answer render separately (Manus/Genspark-style) instead of mixed.
            const accumulated = last.content || '';
            const hasTools = !!(last.toolCalls && last.toolCalls.length > 0);
            const picked = result && result.trim()
              ? pickAgentFinalAnswer(result.trim(), last.agentTimeline, answerSourceRef.current)
              : pickAgentFinalAnswer('', last.agentTimeline, answerSourceRef.current);
            const cleanResult = picked.answer;
            let content: string;
            let thinkingContent: string | undefined;
            if (hasTools && cleanResult) {
              // Find where cleanResult begins in accumulated to split thinking vs answer
              const trimmedAccum = accumulated.trim();
              const trimmedClean = cleanResult.trim();

              // Search for cleanResult's first 50 chars in accumulated
              const searchLen = Math.min(50, trimmedClean.length);
              const searchStr = trimmedClean.substring(0, searchLen);
              const overlapIdx = trimmedAccum.indexOf(searchStr);

              if (overlapIdx > 0) {
                // accumulated = "thinking...answer_start" + cleanResult = "answer_start..."
                // → thinking = part before overlap, content = cleanResult
                content = cleanResult;
                thinkingContent = trimmedAccum.substring(0, overlapIdx).trim() || undefined;
              } else if (overlapIdx === 0) {
                // accumulated starts with the same text as cleanResult
                // → No separate thinking content, just use cleanResult
                content = cleanResult;
                thinkingContent = undefined;
              } else if (trimmedAccum.endsWith(trimmedClean)) {
                // accumulated ends with cleanResult (original working case)
                content = cleanResult;
                thinkingContent = trimmedAccum.slice(0, trimmedAccum.length - trimmedClean.length).trim() || undefined;
              } else {
                // No overlap found — use cleanResult as content, accumulated as thinking
                content = cleanResult;
                thinkingContent = trimmedAccum || undefined;
              }
            } else {
              content = accumulated || result;
              thinkingContent = undefined;
            }

            const updatedTimeline = finalizeAgentTimeline(
              stripReportFromTimeline(last.agentTimeline, cleanResult),
              content,
              hasTools,
            );

            const finalMsg = {
              ...last,
              content,
              thinkingContent,
              streaming: false,
              answerStreaming: false,
              agentTimeline: updatedTimeline,
              agentPlanSteps: settlePlanSteps(last.agentPlanSteps),
              answerSource: picked.source,
            };
            persistMessage(finalMsg, sess.sessionId);

            // 解析 [CANVAS_PUSH] 标记，将 Agent 分析结果推送回画布
            parseAndDispatchCanvasPush(content);

            return [...prev.slice(0, -1), finalMsg];
          }
          return prev;
        });
        setIsLoading(false);
        sess.refreshSessions();
      } else {
        const dynamicLimit = userInput.length > 50 ? 8 : userInput.length > 20 ? 5 : 3;

        let excludePaths: string[] | undefined;
        const lastAssistant = [...messages].reverse().find(m => m.role === 'assistant' && m.sources && m.sources.length > 0);
        const lastUser = [...messages].reverse().find(m => m.role === 'user');
        if (lastAssistant?.sources && lastUser) {
          const prevQuery = lastUser.content.trim().toLowerCase();
          const newQuery = userInput.trim().toLowerCase();
          const isSameQuery = prevQuery === newQuery || prevQuery.includes(newQuery) || newQuery.includes(prevQuery);
          if (!isSameQuery) {
            excludePaths = lastAssistant.sources.map(s => s.file_path);
          }
        }

        await ragSearchAndStream({
          query: userInput,
          searchLimit: dynamicLimit,
          apiUrl: llmConfig.apiUrl,
          apiKey: llmConfig.apiKey || undefined,
          model: llmConfig.model,
          providerId: llmConfig.providerId,
          searchMode: searchMode,
          chatHistory: recentHistory,
          methodology: state.methodology,
          currentFile: state.currentFile || undefined,
          attachedContext: attachedContext || undefined,
          excludePaths,
        });
      }
    } catch (err) {
      if (String(err).includes('abort') || String(err).includes('cancel')) {
        // User-initiated stop already finalized the message in handleStop;
        // still make sure the loading indicators are cleared (a provider
        // error containing "canceled" would otherwise leave the dots forever).
        setShowTyping(false);
        setIsLoading(false);
        setRagProgress(null);
        setMessages((prev) => {
          const last = prev[prev.length - 1];
          if (last?.role === 'assistant' && last.streaming) {
            return [...prev.slice(0, -1), finalizeAgentTraceOnInterrupt(last)];
          }
          return prev;
        });
        return;
      }
      console.error('Chat error:', err);
      setShowTyping(false);
      setRagProgress(null);
      // The bubble gets a plain-language reason; the raw provider error is
      // already logged above.
      const errorText = describeError(err);
      setMessages((prev) => {
        const last = prev[prev.length - 1];
        if (last && (last.streaming || last.isAgentStep)) {
          const errorMsg = finalizeAgentTraceOnInterrupt({
            ...last,
            content: errorText,
            isError: true,
          });
          return [...prev.slice(0, -1), errorMsg];
        }
        return prev;
      });
      setIsLoading(false);
    } finally {
      abortControllerRef.current = null;
      setRagProgress(null);
    }
  };

  const [copied, setCopied] = useState(false);
  const handleExecuteExport = async () => {
    if (!exportSessionId) return;
    try {
      if (!state.vaultPath) {
        alert(isZh ? '请先选择知识库路径' : 'Please select a vault path first');
        return;
      }
      setExportIsRunning(true);
      const filePath = await exportChatSession(exportSessionId, exportFormat, state.vaultPath);
      setExportSuccessPath(filePath);
    } catch (e) {
      console.error('Export failed:', e);
      showToast((isZh ? '导出失败：' : 'Export failed: ') + describeError(e), 'error');
    } finally {
      setExportIsRunning(false);
    }
  };

  const handleCopyPath = () => {
    if (!exportSuccessPath) return;
    navigator.clipboard.writeText(exportSuccessPath);
    setCopied(true);
    setTimeout(() => setCopied(false), 2000);
  };

  const handleSendRef = useRef(handleSend);
  useEffect(() => {
    handleSendRef.current = handleSend;
  });

  // ── Truncate-and-resend ────────────────────────────────────────────
  // Regenerate, edit-and-resend, and error-retry are the same operation with
  // a different anchor: drop the conversation from some user message onward,
  // then re-run that user message. Everything after the anchor is discarded
  // from both React state and sqlite, so a session reload can't resurrect the
  // reply the user just rejected.
  const resendFromUserMessage = useCallback(async (
    userIndex: number,
    overrideContent?: string,
  ) => {
    if (isLoading) return;
    const anchor = messages[userIndex];
    if (!anchor || anchor.role !== 'user') return;

    const query = (overrideContent ?? anchor.content).trim();
    if (!query) return;

    // History is everything strictly before the anchor — handleSend appends
    // the fresh user turn itself.
    const keep = messages.slice(0, userIndex);
    setMessages(keep);

    // Persisted rows for the anchor and everything after it must go too.
    // Non-fatal: a failure here only means a stale row lingers in history.
    try {
      await deleteChatMessagesFrom(sess.sessionId, anchor.id);
    } catch (e) {
      console.warn('[SmartChat] Failed to prune persisted messages:', e);
    }

    await handleSendRef.current(query, undefined, keep);
  }, [isLoading, messages, sess.sessionId]);

  /** Redo the AI reply at `assistantIndex` using the user turn that prompted it. */
  const handleRegenerate = useCallback((assistantIndex: number) => {
    // Walk back to the user message this reply answered.
    for (let i = assistantIndex - 1; i >= 0; i--) {
      if (messages[i].role === 'user') {
        void resendFromUserMessage(i);
        return;
      }
    }
  }, [messages, resendFromUserMessage]);

  /** Replace a sent user message and re-run the turn from there. */
  const handleEditResend = useCallback((userIndex: number, newContent: string) => {
    void resendFromUserMessage(userIndex, newContent);
  }, [resendFromUserMessage]);

  /** Re-run the turn that produced a failed reply. Same path as regenerate. */
  const handleRetryError = useCallback((assistantIndex: number) => {
    handleRegenerate(assistantIndex);
  }, [handleRegenerate]);

  useEffect(() => {
    const handleAgentTaskEvent = (e: Event) => {
      const customEvent = e as CustomEvent<{ prompt: string; mode?: 'agent' | 'rag' }>;
      if (!customEvent.detail || !customEvent.detail.prompt) return;
      const { prompt, mode: targetMode } = customEvent.detail;
      if (targetMode === 'agent' || targetMode === 'rag') {
        setMode(targetMode);
      }
      handleSendRef.current(prompt, targetMode);
    };

    window.addEventListener('zettel:agent-task', handleAgentTaskEvent);
    return () => {
      window.removeEventListener('zettel:agent-task', handleAgentTaskEvent);
    };
  }, []);

  // Canvas → Chat: 监听画布选中节点事件，自动附加笔记到 Chat
  useEffect(() => {
    const handleCanvasSelectionEvent = (e: Event) => {
      const customEvent = e as CustomEvent<{
        source: 'canvas';
        notes: Array<{ name: string; path: string; nodeId: string }>;
        textNodes: Array<{ name: string; content: string; nodeId: string }>;
        prompt: string;
        timestamp: number;
      }>;

      if (!customEvent.detail || customEvent.detail.source !== 'canvas') return;
      const { notes, textNodes, prompt } = customEvent.detail;

      // 将画布选中的笔记附加到 attachedNotes 状态（标记来源为 canvas）
      const canvasNotes = notes.map(n => ({ name: n.name, path: n.path, source: 'canvas' as const }));
      setAttachedNotes(prev => {
        // 避免重复添加
        const existingPaths = new Set(prev.map(p => p.path));
        const newNotes = canvasNotes.filter(n => !existingPaths.has(n.path));
        return [...prev, ...newNotes];
      });

      // 构建附加上下文的说明（包含文本节点内容）
      let additionalContext = '';
      if (textNodes && textNodes.length > 0) {
        const textContents = textNodes.map(t =>
          `--- Canvas Node: ${t.name} ---\n${t.content}\n--- End ---`
        );
        additionalContext = '\n\nThe user has also selected these canvas text nodes:\n\n' + textContents.join('\n\n');
      }

      // 设置输入框为 prompt + 上下文，但不自动发送
      const fullPrompt = additionalContext
        ? `${prompt}${additionalContext}`
        : prompt;

      // 使用 setInput 更新受控 textarea 的值
      setInput(fullPrompt);
      setTimeout(() => {
        if (inputRef.current) {
          inputRef.current.focus();
          inputRef.current.style.height = 'auto';
          inputRef.current.style.height = Math.min(inputRef.current.scrollHeight, 150) + 'px';
        }
      }, 100);
    };

    window.addEventListener('zettel:canvas-selection', handleCanvasSelectionEvent);
    return () => {
      window.removeEventListener('zettel:canvas-selection', handleCanvasSelectionEvent);
    };
  }, []);

  const handleKeyDown = (e: React.KeyboardEvent) => { if (e.key === 'Enter' && !e.shiftKey) { e.preventDefault(); handleSend(); } };

  const autoResize = useCallback(() => {
    const el = inputRef.current;
    if (!el) return;
    el.style.height = 'auto';
    el.style.height = Math.min(el.scrollHeight, 150) + 'px';
  }, []);

  useEffect(() => {
    if (!input) {
      const el = inputRef.current;
      if (el) el.style.height = 'auto';
    }
  }, [input]);

  if (!state.isChatOpen) {
    return (
      <aside className="panel chat-hidden-panel">
        {/* Keep event listeners alive */}
      </aside>
    );
  }

  return (
    <aside
      ref={deskAsideRef}
      className={`panel chat-panel agent-desk ${isWideDesk ? 'agent-desk--wide' : ''}`}
      style={{ width: '100%', height: '100%', position: 'relative' }}
    >
      <ChatHeader
        mode={mode}
        setMode={handleModeChange}
        searchMode={searchMode}
        setSearchMode={setSearchMode}
        isLoading={isLoading}
        showSessionList={sess.showSessionList}
        setShowSessionList={sess.setShowSessionList}
        showKnowledgePanel={showKnowledgePanel}
        setShowKnowledgePanel={setShowKnowledgePanel}
        toggleChat={toggleChat}
        onNewSession={handleNewSession}
        sessionTitle={sess.sessions.find(s => s.id === sess.sessionId)?.title}
        hasPendingApproval={messages.some(m => m.isApprovalRequest)}
      />

      <div className="agent-desk__container">
        {/* Floating Dropdown: Knowledge / Context Inspector */}
        {showKnowledgePanel && (
          <>
            <div
              className="chat-dropdown-backdrop"
              onClick={() => setShowKnowledgePanel(false)}
            />
            <div className="chat-dropdown-menu chat-dropdown-inspector" role="dialog" aria-label="Context Inspector">
              <KnowledgePanel
                contextPackage={knowledgeContext}
                runId={knowledgeRunId}
                onOpenCenter={() => {
                  setShowKnowledgePanel(false);
                  setView('knowledge');
                }}
                onOpenSource={(loc) => {
                  setShowKnowledgePanel(false);
                  openLocator(loc);
                }}
                onClose={() => setShowKnowledgePanel(false)}
              />
            </div>
          </>
        )}

        {/* Floating Dropdown: Session History List */}
        {sess.showSessionList && (
          <>
            <div
              className="chat-dropdown-backdrop"
              onClick={() => sess.setShowSessionList(false)}
            />
            <div className="chat-dropdown-menu chat-dropdown-sessions" role="dialog" aria-label="Session History">
              <SessionListPanel
                sessions={sess.sessions}
                sessionId={sess.sessionId}
                editingSessionId={sess.editingSessionId}
                editTitle={sess.editTitle}
                lockedSessionId={isLoading ? sess.sessionId : null}
                onLoadSession={(sid) => {
                  handleLoadSession(sid);
                  sess.setShowSessionList(false);
                }}
                onNewSession={() => {
                  handleNewSession();
                  sess.setShowSessionList(false);
                }}
                onDelete={(sid) => handleDeleteSession(sid)}
                onStartRename={(sid, title) => { sess.setEditTitle(title); sess.setEditingSessionId(sid); }}
                onRename={sess.handleRenameSession}
                onExport={(sid) => {
                  setExportSessionId(sid);
                  setExportFormat('markdown');
                  setExportSuccessPath(null);
                  setExportModalOpen(true);
                }}
                onEditTitleChange={sess.setEditTitle}
              />
            </div>
          </>
        )}

        <div className="agent-desk__main">

          <ChatMessageList
            messages={messages}
            messagesEndRef={messagesEndRef}
            mode={mode}
            searchMode={searchMode}
            ragProgress={ragProgress}
            showTyping={showTyping}
            isLoading={isLoading}
            expandedToolCalls={expandedToolCalls}
            toggleToolCallExpand={toggleToolCallExpand}
            activeTemplates={activeTemplates}
            onSelectTemplate={(prompt) => {
              setInput(prompt);
              setTimeout(() => {
                autoResize();
                inputRef.current?.focus();
              }, 50);
            }}
            onApprovalResolved={(approvalId, approved) => {
              // 审批卡片已操作:把它从 approval 卡片变形为普通状态消息(避免永久转圈)
              setMessages((prev) => prev.map((m) => {
                if (m.approvalId !== approvalId) return m;
                return {
                  ...m,
                  isApprovalRequest: false,
                  // approved → 前端只显示"已批准";rejected → 显示拒绝原因(由后端 ToolEnd 触发后续)
                  content: approved
                    ? (isZh ? '已批准该操作' : 'Approved')
                    : (isZh ? '已拒绝该操作' : 'Rejected'),
                  isError: !approved,
                };
              }));
            }}
            onRegenerate={handleRegenerate}
            onEditResend={handleEditResend}
            onRetryError={handleRetryError}
            onScroll={handleMessagesScroll}
            showScrollToBottom={showScrollToBottom}
            onScrollToBottom={scrollToBottom}
            isZh={isZh}
          />

          <div className="panel-footer">
            {/* Preflight scope & status strip WITH Context Token Meter (OUTSIDE Composer, adjacent to Composer) */}
            <div className="chat-preflight-bar">
              <div className="chat-preflight-scope">
                <span className="chat-preflight-dot" />
                <span>{state.vaultPath ? state.vaultPath.split(/[\\/]/).pop()?.replace(/\s*demo\s*/i, '').trim() || (isZh ? '全库范围' : 'Whole Vault') : (isZh ? '全库范围' : 'Whole Vault')}</span>
                <span>·</span>
                <span>{mode === 'agent' ? (isZh ? '自主 Agent 模式' : 'Agent Mode') : `${searchMode.toUpperCase()} 检索`}</span>
              </div>

              {/* 上下文占用：放在 Composer 外面，紧紧挨着 Composer 顶栏 */}
              <div className="chat-context-meter" ref={usageRef}>
                <button
                  className={`chat-context-meter-chip ${usageOpen ? 'is-open' : ''}`}
                  onClick={() => setUsageOpen(v => !v)}
                  aria-expanded={usageOpen}
                  title={isZh ? '上下文容量与缓存复用' : 'Context capacity & cache reuse'}
                >
                  {contextMeter.ratio !== null && (
                    <span className="chat-context-meter-track" aria-hidden="true">
                      <span
                        className="chat-context-meter-fill"
                        style={{ width: `${Math.round(contextMeter.ratio * 100)}%` }}
                      />
                    </span>
                  )}
                  <span>
                    {!contextMeter.measured && '~'}
                    {contextMeter.ratio !== null
                      ? `${(contextMeter.ratio * 100).toFixed(0)}%`
                      : formatTokens(contextMeter.used)}
                  </span>
                </button>
                {usageOpen && (
                  <div className="chat-context-meter-panel" role="dialog">
                    <div className="chat-context-meter-row">
                      <span className="chat-context-meter-label">
                        {isZh ? '上下文容量' : 'Context used'}
                      </span>
                      <span className="chat-context-meter-value">
                        {!contextMeter.measured && '~'}
                        {contextMeter.window > 0
                          ? `${formatTokens(contextMeter.used)}/${formatTokens(contextMeter.window)} (${(contextMeter.ratio! * 100).toFixed(1)}%)`
                          : `${formatTokens(contextMeter.used)} tokens`}
                      </span>
                    </div>
                    {contextMeter.ratio !== null && (
                      <div className="chat-context-meter-track is-wide" aria-hidden="true">
                        <span
                          className="chat-context-meter-fill"
                          style={{ width: `${Math.round(contextMeter.ratio * 100)}%` }}
                        />
                      </div>
                    )}
                    {contextMeter.hit !== null && (
                      <div className="chat-context-meter-row">
                        <span className="chat-context-meter-label">
                          {isZh ? '平均缓存命中率' : 'Avg. cache hit rate'}
                        </span>
                        <span className="chat-context-meter-value">
                          {(contextMeter.hit * 100).toFixed(0)}%
                        </span>
                      </div>
                    )}
                    <div className="chat-context-meter-note">
                      {contextMeter.measured
                        ? (isZh
                          ? '容量按最近一轮送进模型的 prompt 计（含缓存复用部分），命中率按本会话 prompt 加权。'
                          : 'Capacity is the last turn’s prompt (cached part included); hit rate is prompt-weighted across this session.')
                        : (isZh
                          ? `估算值（~）：对话约 ${formatTokens(contextMeter.messagesPart)}，系统提示约 ${formatTokens(contextMeter.system ?? 0)}，工具定义约 ${formatTokens(contextMeter.tools ?? 0)}。本轮结算后换成后端的真实计数。`
                          : `Estimate (~): ~${formatTokens(contextMeter.messagesPart)} from messages, ~${formatTokens(contextMeter.system ?? 0)} system prompt, ~${formatTokens(contextMeter.tools ?? 0)} tool schemas. Replaced by the backend’s real count after this turn settles.`)}
                    </div>
                  </div>
                )}
              </div>
            </div>

            {/* Context row — which notes this turn will be able to read. */}
            {attachedNotes.length > 0 && (
              <div className="chat-context-row" aria-label={isZh ? '本轮附带的笔记' : 'Notes attached to this turn'}>
                {attachedNotes.map((note, idx) => (
                  <span
                    key={`${note.path}-${idx}`}
                    className={`chat-attached-note-chip ${note.source === 'canvas' ? 'from-canvas' : ''}`}
                    title={note.path}
                  >
                    {note.source === 'canvas'
                      ? <IconCanvas size={11} />
                      : <IconFile size={11} />}
                    <span className="chat-attached-note-name">{note.name}</span>
                    {note.source === 'canvas' && (
                      <span className="chip-canvas-badge">
                        {isZh ? '画布' : 'Canvas'}
                      </span>
                    )}
                    <button
                      className="chat-attached-note-remove"
                      onClick={() => setAttachedNotes(prev => prev.filter((_, i) => i !== idx))}
                      title={t('common.remove' as any) || 'Remove'}
                      aria-label={t('common.remove' as any) || 'Remove'}
                    >
                      <IconX size={10} />
                    </button>
                  </span>
                ))}
              </div>
            )}

            {/* Input container V2 — elevated card (Composer) */}
            <div className={`chat-input-container ${isLoading ? 'is-working' : ''}`}>
              {/* Travelling gradient on the border while the assistant works (after VS Code's chat input). */}
              <span className="chat-input-working-ring" aria-hidden="true" />
              <textarea
                ref={inputRef}
                className="chat-input-textarea"
                rows={1}
                placeholder={mode === 'agent' ? t('chat.agentPlaceholder') : t('chat.placeholder')}
                value={input}
                onChange={(e) => { setInput(e.target.value); autoResize(); }}
                onKeyDown={handleKeyDown}
                disabled={isLoading}
                title={isLoading ? t('chat.inputDisabledTip' as any) : undefined}
              />
              <div className="chat-input-bar">
                <div className="chat-input-bar-left">
                  {/* 1. 联网搜索开关 (位于最左侧) */}
                  <button
                    className={`chat-feature-btn ${webSearch ? 'active-search' : ''}`}
                    onClick={() => setWebSearch(prev => !prev)}
                    title={isZh ? '联网搜索' : 'Web Search'}
                  >
                    <IconGlobe size={12} />
                    <span>{isZh ? '联网' : 'Web'}</span>
                  </button>

                  {/* 2. Cursor / VS Code 风格模式选择器 */}
                  <div className="composer-mode-dropdown-wrapper" ref={modeDropdownRef}>
                    <button
                      className={`composer-mode-trigger ${modeDropdownOpen ? 'is-open' : ''} ${isLoading ? 'locked' : ''}`}
                      onClick={() => !isLoading && setModeDropdownOpen(prev => !prev)}
                      disabled={isLoading}
                      title={isZh ? '点击切换对话模式与检索策略' : 'Switch Execution Mode & Strategy'}
                      aria-haspopup="listbox"
                      aria-expanded={modeDropdownOpen}
                    >
                      <span className="composer-mode-trigger-icon">
                        {mode === 'agent' ? <IconRobot size={12} /> : <IconSearch size={12} />}
                      </span>
                      <span className="composer-mode-trigger-label">
                        {mode === 'agent'
                          ? (isZh ? 'Agent 模式' : 'Agent')
                          : `RAG · ${searchMode === 'hybrid' ? (isZh ? '混合' : 'Hybrid') : searchMode === 'vector' ? (isZh ? '向量' : 'Vector') : (isZh ? '全文' : 'FTS')}`}
                      </span>
                      <IconChevronDown size={10} />
                    </button>

                    {modeDropdownOpen && (
                      <div className="composer-mode-menu" role="listbox">
                        <div className="composer-mode-menu-section-title">
                          {isZh ? '执行模式 · MODE' : 'EXECUTION MODE'}
                        </div>

                        {/* Agent Option */}
                        <button
                          role="option"
                          aria-selected={mode === 'agent'}
                          className={`composer-mode-menu-item ${mode === 'agent' ? 'is-selected' : ''}`}
                          onClick={() => {
                            handleModeChange('agent');
                            setModeDropdownOpen(false);
                          }}
                        >
                          <div className="composer-mode-menu-item-icon agent-icon">
                            <IconRobot size={14} />
                          </div>
                          <div className="composer-mode-menu-item-content">
                            <div className="composer-mode-menu-item-header">
                              <span className="composer-mode-menu-item-title">
                                {isZh ? 'Agent 自主模式' : 'Autonomous Agent'}
                              </span>
                              {mode === 'agent' && <span className="composer-mode-menu-check">✓</span>}
                            </div>
                            <div className="composer-mode-menu-item-desc">
                              {isZh ? '自主规划、多步工具调用、图谱推演与笔记编辑' : 'Autonomous planning, tools & note edits'}
                            </div>
                          </div>
                        </button>

                        {/* RAG Option Container */}
                        <div className={`composer-mode-rag-container ${mode === 'rag' ? 'is-active' : ''}`}>
                          <button
                            role="option"
                            aria-selected={mode === 'rag'}
                            className={`composer-mode-menu-item ${mode === 'rag' ? 'is-selected' : ''}`}
                            onClick={() => {
                              handleModeChange('rag');
                              // Do not close so user can select strategy
                            }}
                          >
                            <div className="composer-mode-menu-item-icon rag-icon">
                              <IconSearch size={14} />
                            </div>
                            <div className="composer-mode-menu-item-content">
                              <div className="composer-mode-menu-item-header">
                                <span className="composer-mode-menu-item-title">
                                  {isZh ? 'RAG 知识检索' : 'RAG Grounding'}
                                </span>
                                {mode === 'rag' && <span className="composer-mode-menu-check">✓</span>}
                              </div>
                              <div className="composer-mode-menu-item-desc">
                                {isZh ? '精准检索知识库切片问答，只读无副作用' : 'Read-only context retrieval & Q&A'}
                              </div>
                            </div>
                          </button>

                          {/* Strategy selector directly below RAG */}
                          {mode === 'rag' && (
                            <div className="composer-mode-strategy-section">
                              <div className="composer-mode-strategy-header">
                                <span className="composer-mode-strategy-title">
                                  {isZh ? '选择检索策略：' : 'Retrieval Strategy:'}
                                </span>
                              </div>
                              <div className="composer-mode-strategy-group" role="tablist">
                                {SEARCH_MODES.map(m => (
                                  <button
                                    key={m.key}
                                    role="tab"
                                    aria-selected={searchMode === m.key}
                                    className={`composer-mode-strategy-btn ${searchMode === m.key ? 'is-active' : ''}`}
                                    onClick={(e) => {
                                      e.stopPropagation();
                                      setSearchMode(m.key);
                                      setModeDropdownOpen(false);
                                    }}
                                    title={t(`search.${m.key}Desc` as any)}
                                  >
                                    <span>{isZh ? m.labelZh : m.label}</span>
                                    {searchMode === m.key && <span className="composer-mode-strategy-check">✓</span>}
                                  </button>
                                ))}
                              </div>
                            </div>
                          )}
                        </div>
                      </div>
                    )}
                  </div>
                </div>
                <div className="chat-input-bar-right">
                  {isLoading ? (
                    <button
                      className="chat-send-btn-v2 is-stop"
                      onClick={handleStop}
                      title={t('chat.stopGeneration' as any)}
                    >
                      <svg width={14} height={14} viewBox="0 0 24 24" fill="currentColor">
                        <rect x="6" y="6" width="12" height="12" rx="2" />
                      </svg>
                    </button>
                  ) : (
                    <button
                      className="chat-send-btn-v2"
                      onClick={() => handleSend()}
                      disabled={(!input.trim() && attachedNotes.length === 0) || !isLlmConfigured(llmConfig)}
                      title={!isLlmConfigured(llmConfig)
                        ? t('common.needsModel')
                        : !input.trim() ? t('chat.inputEmptyTip' as any) : undefined}
                    >
                      <IconSend size={15} />
                    </button>
                  )}
                </div>
              </div>
            </div>
          </div>
        </div>
      </div>

      {/* Custom Export Modal */}
      <Modal
        isOpen={exportModalOpen}
        onClose={() => setExportModalOpen(false)}
        title={isZh ? '导出聊天会话' : 'Export Chat Session'}
        style={{ maxWidth: '400px', width: '90%' }}
      >
        <div style={{ padding: 'var(--space-4)', display: 'flex', flexDirection: 'column', gap: 'var(--space-4)' }}>
          {!exportSuccessPath ? (
            <>
              <div style={{ fontSize: 'var(--type-secondary)', color: 'var(--text-secondary)', lineHeight: 1.5 }}>
                {isZh ? '请选择导出格式，会话记录将自动保存至您的当前知识库根目录下。' : 'Please select the export format. The chat log will be saved to your vault root.'}
              </div>
              <div className="export-format-options" style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 'var(--space-3)' }}>
                <div role="button" tabIndex={0} onKeyDown={activateOnKey}
                  className={`export-format-card ${exportFormat === 'markdown' ? 'active' : ''}`}
                  onClick={() => setExportFormat('markdown')}
                >
                  <div className="export-format-icon">
                    <svg width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2"><path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"/><polyline points="14 2 14 8 20 8"/></svg>
                  </div>
                  <div className="export-format-title">Markdown</div>
                  <div className="export-format-desc">{isZh ? '适合阅读与归档 (.md)' : 'Best for reading (.md)'}</div>
                </div>

                <div role="button" tabIndex={0} onKeyDown={activateOnKey}
                  className={`export-format-card ${exportFormat === 'json' ? 'active' : ''}`}
                  onClick={() => setExportFormat('json')}
                >
                  <div className="export-format-icon">
                    <svg width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2"><polygon points="12 2 2 7 12 12 22 7 12 2"/><polyline points="2 17 12 22 22 17"/><polyline points="2 12 12 17 22 12"/></svg>
                  </div>
                  <div className="export-format-title">JSON</div>
                  <div className="export-format-desc">{isZh ? '适合数据分析 (.json)' : 'Best for analysis (.json)'}</div>
                </div>
              </div>

              <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 'var(--space-2)', marginTop: 'var(--space-2)' }}>
                <button className="btn btn-ghost" onClick={() => setExportModalOpen(false)} disabled={exportIsRunning}>
                  {isZh ? '取消' : 'Cancel'}
                </button>
                <button className="btn btn-primary" onClick={handleExecuteExport} disabled={exportIsRunning} style={{ minWidth: '80px' }}>
                  {exportIsRunning ? (isZh ? '导出中...' : 'Exporting...') : (isZh ? '确认导出' : 'Confirm')}
                </button>
              </div>
            </>
          ) : (
            <>
              <div style={{ display: 'flex', flexDirection: 'column', alignItems: 'center', gap: 'var(--space-3)', padding: 'var(--space-2) 0' }}>
                <div className="export-success-icon">
                  <svg width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="3"><polyline points="20 6 9 17 4 12"/></svg>
                </div>
                <div style={{ fontSize: 'var(--type-body)', fontWeight: 600, color: 'var(--text-primary)' }}>
                  {isZh ? '会话导出成功！' : 'Session Exported Successfully!'}
                </div>
              </div>

              <div style={{ display: 'flex', flexDirection: 'column', gap: 'var(--space-1.5)' }}>
                <span style={{ fontSize: 'var(--type-secondary)', fontWeight: 500, color: 'var(--text-tertiary)' }}>
                  {isZh ? '文件保存路径：' : 'File Saved Path:'}
                </span>
                <input
                  type="text"
                  readOnly
                  value={exportSuccessPath}
                  className="input"
                  style={{
                    fontSize: 'var(--type-secondary)',
                    fontFamily: 'var(--font-mono)',
                    background: 'var(--bg-tertiary)',
                    border: '1px solid var(--border-subtle)',
                    padding: '8px 10px',
                    borderRadius: 'var(--radius-md)',
                    color: 'var(--text-secondary)',
                    width: '100%',
                  }}
                  onClick={(e) => (e.target as HTMLInputElement).select()}
                />
              </div>

              <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 'var(--space-2)', marginTop: 'var(--space-2)' }}>
                <button className="btn btn-ghost" onClick={handleCopyPath} style={{ minWidth: '90px' }}>
                  {copied ? (isZh ? '已复制！' : 'Copied!') : (isZh ? '复制文件路径' : 'Copy Path')}
                </button>
                <button className="btn btn-primary" onClick={() => setExportModalOpen(false)}>
                  {isZh ? '完成' : 'Done'}
                </button>
              </div>
            </>
          )}
        </div>
      </Modal>
    </aside>
  );
}
