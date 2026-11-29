import { RefObject, useState, useRef, useEffect, useCallback } from 'react';
import { activateOnKey } from '../../lib/a11y';
import { GraphData, chatWithLlm } from '../../lib/tauri';
import { t } from '../../lib/i18n';

import {
  METHODOLOGY_TYPES,
  RelationFilter,
} from './graphHelpers';
import { getNoteColorMap, getRelationFilterConfig, getRelationTypes } from '../../lib/vizPalette';
import { useVizTheme } from '../../lib/useVizTheme';
import { type ForceParams, DEFAULT_FORCE_PARAMS } from './PixiGraph';

interface GraphHudProps {
  rawGraphData: GraphData;
  linkCount: number;
  semanticCount: number;
  semanticThreshold: number;
  setSemanticThreshold: (val: number) => void;
  hudCollapsed: boolean;
  setHudCollapsed: (collapsed: boolean | ((p: boolean) => boolean)) => void;
  isZh: boolean;
  state: any;
  selectedCluster: number | null;
  setSelectedCluster: (cluster: number | null) => void;
  relationFilter: RelationFilter;
  setRelationFilter: (rf: RelationFilter) => void;
  isLocalMode: boolean;
  setIsLocalMode: (mode: boolean) => void;
  focusNodeId: string | null;
  setFocusNodeId: (id: string | null) => void;
  localDepth: number;
  setLocalDepth: (depth: number) => void;
  hideOrphans: boolean;
  setHideOrphans: (hide: boolean) => void;
  folderFilter: Set<string>;
  setFolderFilter: (filter: Set<string> | ((p: Set<string>) => Set<string>)) => void;
  showFolderPicker: boolean;
  setShowFolderPicker: (show: boolean | ((p: boolean) => boolean)) => void;
  folderPickerRef: RefObject<HTMLDivElement | null>;
  folderBtnRef: RefObject<HTMLDivElement | null>;
  handleFilterSwitch: (cb: () => void) => void;
  forceParams: ForceParams;
  setForceParams: (p: ForceParams | ((prev: ForceParams) => ForceParams)) => void;
}

export function GraphHud({
  rawGraphData,
  linkCount,
  semanticCount,
  semanticThreshold,
  setSemanticThreshold,
  hudCollapsed,
  setHudCollapsed,
  isZh,
  state,
  selectedCluster,
  setSelectedCluster,
  relationFilter,
  setRelationFilter,
  isLocalMode,
  setIsLocalMode,
  focusNodeId,
  setFocusNodeId,
  localDepth,
  setLocalDepth,
  hideOrphans,
  setHideOrphans,
  folderFilter,
  setFolderFilter,
  showFolderPicker,
  setShowFolderPicker,
  folderPickerRef,
  folderBtnRef,
  handleFilterSwitch,
  forceParams,
  setForceParams,
}: GraphHudProps) {
  useVizTheme();
  const noteColors = getNoteColorMap();
  const relationFilterConfig = getRelationFilterConfig();
  const relationTypes = getRelationTypes();
  const methodologyKey = state.methodology || 'generic';
  const noteTypeLegend = METHODOLOGY_TYPES[methodologyKey] ?? METHODOLOGY_TYPES.generic;
  const relColor = (type: string) =>
    relationTypes.find((r) => r.type === type)?.color ?? 'var(--text-secondary)';

  // Local slider states for lag-free dragging
  const [localCenterStrength, setLocalCenterStrength] = useState(forceParams.centerStrength);
  const [localChargeStrength, setLocalChargeStrength] = useState(forceParams.chargeStrength);
  const [localLinkStrength, setLocalLinkStrength] = useState(forceParams.linkStrength);
  const [localLinkDistance, setLocalLinkDistance] = useState(forceParams.linkDistance);

  useEffect(() => {
    setLocalCenterStrength(forceParams.centerStrength);
    setLocalChargeStrength(forceParams.chargeStrength);
    setLocalLinkStrength(forceParams.linkStrength);
    setLocalLinkDistance(forceParams.linkDistance);
  }, [forceParams]);

  const debounceTimerRef = useRef<any>(null);
  const hudBodyRef = useRef<HTMLDivElement>(null);

  // The cluster list used to live inline in the island row, which made the bar
  // grow with the number of clusters and needed its own overflow detection plus
  // a wheel-to-horizontal-scroll shim. It now lives in a popover, so the bar has
  // a fixed set of controls and none of that machinery is required.

  const updateParentParams = useCallback((newParams: Partial<ForceParams>) => {
    if (debounceTimerRef.current !== null) {
      clearTimeout(debounceTimerRef.current);
    }
    debounceTimerRef.current = setTimeout(() => {
      setForceParams(prev => ({ ...prev, ...newParams }));
    }, 120);
  }, [setForceParams]);

  useEffect(() => {
    return () => {
      if (debounceTimerRef.current !== null) {
        clearTimeout(debounceTimerRef.current);
      }
    };
  }, []);
  // Folder calculation
  const organizedFolders = new Set<string>();
  if (rawGraphData) {
    for (const node of rawGraphData.nodes) {
      if (node.note_type && node.note_type !== 'unknown' && node.note_type !== '') {
        const normId = node.id.replace(/\\/g, '/');
        for (const vp of state.vaultPaths || []) {
          const normVp = vp.replace(/\\/g, '/');
          if (normId.startsWith(normVp)) {
            organizedFolders.add(vp);
            break;
          }
        }
      }
    }
  }

  const folderColors = ['#10B981', '#3B82F6', '#F59E0B', '#EF4444', '#8B5CF6', '#EC4899'];
  const MAX_INLINE = 10;
  const hasMore = (state.vaultPaths || []).length > MAX_INLINE;
  const inlinePaths = hasMore ? state.vaultPaths.slice(0, MAX_INLINE) : (state.vaultPaths || []);

  const [showSettings, setShowSettings] = useState(false);
  const [showClusterPicker, setShowClusterPicker] = useState(false);
  const [activeSettingsTab, setActiveSettingsTab] = useState<'filter' | 'legend' | 'forces'>('filter');
  const [showHelp, setShowHelp] = useState(false);
  const [aiSummary, setAiSummary] = useState<string | null>(null);
  const [isSummarizing, setIsSummarizing] = useState(false);

  const settingsBtnRef = useRef<HTMLDivElement>(null);
  const settingsPopoverRef = useRef<HTMLDivElement>(null);
  const clusterBtnRef = useRef<HTMLDivElement>(null);
  const clusterPopoverRef = useRef<HTMLDivElement>(null);

  // Close popovers on click outside
  useEffect(() => {
    const handleGlobalClick = (e: MouseEvent) => {
      if (showSettings &&
          settingsPopoverRef.current &&
          settingsBtnRef.current &&
          !settingsPopoverRef.current.contains(e.target as Node) &&
          !settingsBtnRef.current.contains(e.target as Node)) {
        setShowSettings(false);
      }
      if (showClusterPicker &&
          clusterPopoverRef.current &&
          clusterBtnRef.current &&
          !clusterPopoverRef.current.contains(e.target as Node) &&
          !clusterBtnRef.current.contains(e.target as Node)) {
        setShowClusterPicker(false);
      }
      if (showHelp) {
        const helpEl = document.querySelector('.kg-help-popover');
        const target = e.target as Node;
        if (helpEl && !helpEl.contains(target)) {
          setShowHelp(false);
        }
      }
    };
    document.addEventListener('mousedown', handleGlobalClick);
    return () => document.removeEventListener('mousedown', handleGlobalClick);
  }, [showSettings, showHelp, showClusterPicker]);

  const toggleFolder = (vp: string) => {
    handleFilterSwitch(() => {
      if (folderFilter.size === 0) {
        const next = new Set<string>((state.vaultPaths || []) as string[]);
        next.delete(vp);
        setFolderFilter(next);
        return;
      }
      const next = new Set<string>(folderFilter);
      if (next.has(vp)) next.delete(vp); else next.add(vp);
      if (next.size === state.vaultPaths.length) setFolderFilter(new Set());
      else setFolderFilter(next);
    });
  };

  const renderFolderRow = (vp: string, idx: number) => {
    const color = folderColors[idx % folderColors.length];
    const name = vp.replace(/\\/g, '/').split('/').filter(Boolean).pop() || vp;
    const isOrganized = organizedFolders.has(vp);
    const isChecked = folderFilter.size === 0 || folderFilter.has(vp);
    return (
      <label
        key={vp}
        className={`kg-folder-option ${!isOrganized ? 'disabled' : ''}`}
        title={isOrganized ? vp : (isZh ? '未经 AI 整理，请先运行智能整理' : 'Not organized yet')}
      >
        <input
          type="checkbox"
          checked={isChecked}
          disabled={!isOrganized}
          onChange={() => toggleFolder(vp)}
          className="kg-folder-checkbox"
          style={{ accentColor: isOrganized ? color : undefined }}
        />
        <span className="kg-folder-color-badge" style={{ backgroundColor: color }} />
        <span className="kg-folder-text">{name}</span>
      </label>
    );
  };

  const handleExplainCluster = async () => {
    if (isSummarizing) return;
    setIsSummarizing(true);
    setAiSummary(null);

    const methodology = state.methodology || 'zettelkasten';
    const nodes = rawGraphData.nodes || [];

    if (selectedCluster !== null) {
      // ── Specific Cluster Interpretation ──
      const clusterNodes = nodes.filter(n => n.cluster === selectedCluster);
      if (clusterNodes.length === 0) {
        setAiSummary(isZh ? "当前聚类没有活跃笔记。" : "No active notes in this cluster.");
        setIsSummarizing(false);
        return;
      }
      const clusterInfo = clusterNodes.map(n => ({
        title: n.label,
        type: n.note_type || 'unknown',
        importance: Math.round((n.pagerank ?? 0) * 100) / 100,
      })).slice(0, 30);
      const hubNode = clusterInfo.reduce((max, n) => n.importance > max.importance ? n : max, clusterInfo[0]);
      const typeBreakdown = clusterInfo.reduce((acc, n) => { acc[n.type] = (acc[n.type] || 0) + 1; return acc; }, {} as Record<string, number>);
      const typeSummary = Object.entries(typeBreakdown).sort((a, b) => b[1] - a[1]).map(([t, c]) => `${t}:${c}`).join(', ');

      const prompt = isZh
        ? `你是一个${methodology.toUpperCase()}知识管理体系的专家。以下是知识图谱中第${selectedCluster}簇的笔记信息：

笔记列表（共${clusterInfo.length}篇）：
${clusterInfo.map(n => `- 《${n.title}》类型:${n.type} 重要度:${n.importance}`).join('\n')}

类型分布：${typeSummary}
核心枢纽：《${hubNode.title}》（重要度最高）

请用简短精炼的语言（不超过60字）概括这个聚类的核心主题，并指出最关键的枢纽笔记和一条拓展建议。格式：核心主题｜枢纽：《标题》｜建议：一句话。不要包含前导词。`
        : `You are an expert in the ${methodology.toUpperCase()} knowledge management system. Below is cluster #${selectedCluster}:

Notes (${clusterInfo.length} total):
${clusterInfo.map(n => `- "${n.title}" type:${n.type} importance:${n.importance}`).join('\n')}

Type distribution: ${typeSummary}
Hub node: "${hubNode.title}" (highest importance)

In under 25 words, summarize this cluster's core theme, identify the hub note, and suggest one expansion direction. Format: Theme | Hub: "title" | Suggestion: one sentence. No introductory words.`;

      try {
        const response = await chatWithLlm({
          messages: [{ role: 'user', content: prompt }],
          apiUrl: state.llmConfig?.apiUrl,
          apiKey: state.llmConfig?.apiKey,
          model: state.llmConfig?.model,
          providerId: state.llmConfig?.providerId,
        });
        setAiSummary(response.content.trim());
      } catch (err) {
        console.error("AI cluster explanation failed:", err);
        setAiSummary(isZh ? "AI 智能解读失败，请检查模型配置。" : "AI explanation failed. Please check LLM configuration.");
      } finally {
        setIsSummarizing(false);
      }
    } else {
      // ── Whole Vault Graph Bird's-Eye Synthesis ──
      if (nodes.length === 0) {
        setAiSummary(isZh ? "当前知识图谱为空。" : "Graph is currently empty.");
        setIsSummarizing(false);
        return;
      }
      const sortedNodes = [...nodes].sort((a, b) => (b.pagerank ?? 0) - (a.pagerank ?? 0));
      const topHubs = sortedNodes.slice(0, 5).map(n => `《${n.label}》`);
      const clustersCount = rawGraphData.clusters?.length || 0;

      const prompt = isZh
        ? `你是一个${methodology.toUpperCase()}知识管理体系专家。请对当前全库知识图谱进行宏观鸟瞰解读：
- 节点总数：${nodes.length}篇，双链数：${linkCount}条，语义关联：${semanticCount}条，知识聚类：${clustersCount}个
- 核心枢纽笔记TOP5：${topHubs.join('、')}

请用精炼语言（不超过70字）输出：知识库宏观架构概览、核心知识支柱及下一步知识图谱演进建议。格式：核心主题｜枢纽：${topHubs.slice(0, 2).join('、')}｜建议：演进建议。不要包含前导词。`
        : `You are a PKM expert. Provide a bird's-eye macro summary of this knowledge graph:
- Total nodes: ${nodes.length}, links: ${linkCount}, semantic links: ${semanticCount}, clusters: ${clustersCount}
- Top hub notes: ${topHubs.join(', ')}

In under 30 words, provide: Macro Theme | Hub: Top hubs | Suggestion: network evolution advice. No introductory words.`;

      try {
        const response = await chatWithLlm({
          messages: [{ role: 'user', content: prompt }],
          apiUrl: state.llmConfig?.apiUrl,
          apiKey: state.llmConfig?.apiKey,
          model: state.llmConfig?.model,
          providerId: state.llmConfig?.providerId,
        });
        setAiSummary(response.content.trim());
      } catch (err) {
        console.error("AI global graph explanation failed:", err);
        setAiSummary(isZh ? "AI 全局图谱解读失败，请检查模型配置。" : "AI global graph explanation failed. Please check LLM configuration.");
      } finally {
        setIsSummarizing(false);
      }
    }
  };

  const clusterList = rawGraphData.clusters || [];
  const clusterCount = clusterList.length;
  const activeCluster = selectedCluster === null
    ? null
    : clusterList.find(c => c.id === selectedCluster) ?? null;

  return (
    <>
      {/* Standalone Folder Picker (top-right) */}
      {state.vaultPaths && state.vaultPaths.length > 1 && (
        <div className="kg-hud kg-folder-picker-wrap">
          <div role="button" tabIndex={0} onKeyDown={activateOnKey}
            ref={folderBtnRef}
            className={`kg-folder-picker-btn ${showFolderPicker ? 'active' : ''}`}
            onClick={(e) => { e.stopPropagation(); setShowFolderPicker(p => !p); }}
            title={isZh ? '筛选工作空间目录' : 'Filter Workspaces'}
          >
            <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2.5"><path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"/></svg>
            <span>{isZh ? '工作空间筛选' : 'Workspace Filter'}</span>
            <svg width="8" height="8" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="3"><polyline points="6 9 12 15 18 9"/></svg>
          </div>

          {showFolderPicker && (
            <div role="button" tabIndex={0} onKeyDown={activateOnKey}
              ref={folderPickerRef}
              className="kg-folder-picker-dropdown"
              onClick={(e) => e.stopPropagation()}
            >
              <div className="kg-folder-picker-header">
                <span>{isZh ? '选择显示的工作空间' : 'Select Workspaces'}</span>
                <button
                  className="btn btn-xs btn-ghost"
                  onClick={() => handleFilterSwitch(() => setFolderFilter(new Set()))}
                  disabled={folderFilter.size === 0}
                >
                  {isZh ? '全部重置' : 'Reset All'}
                </button>
              </div>
              <div className="kg-folder-options-list">
                {inlinePaths.map((vp: string, idx: number) => renderFolderRow(vp, idx))}
              </div>
            </div>
          )}
        </div>
      )}

      {/* AI Summary Bubble Overlay (Glassmorphism, displayed right above the HUD) */}
      {(isSummarizing || aiSummary) && (
        <div className="kg-ai-summary-bubble" onClick={(e) => e.stopPropagation()}>
          <div className="kg-ai-summary-header">
            <span className="kg-ai-summary-title">
              <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2.5" className={`kg-ai-sparkle ${isSummarizing ? 'spin' : ''}`}>
                <path d="M12 2v2M12 20v2M4.93 4.93l1.41 1.41M17.66 17.66l1.41 1.41M2 12h2M20 12h2M6.34 17.66l-1.41 1.41M19.07 4.93l-1.41 1.41"/>
              </svg>
              {isZh ? 'AI 专题解读' : 'AI Cluster Summary'}
            </span>
            <button className="kg-ai-summary-close" onClick={() => setAiSummary(null)}>×</button>
          </div>
          <div className="kg-ai-summary-body">
            {isSummarizing ? (
              <div className="kg-ai-loading">
                <span className="kg-spinner" />
                <span>{isZh ? 'AI 正在阅读卡片并提炼专题...' : 'AI is reading notes and summarizing...'}</span>
              </div>
            ) : (
              <div className="kg-ai-summary-content">
                {(() => {
                  // Parse the summary text into sections
                  const text = aiSummary || '';
                  const sections: { type: 'topic' | 'hub' | 'advice'; text: string }[] = [];
                  
                  // Split by ｜ or | delimiter
                  const parts = text.split(/[｜|]/).map(p => p.trim()).filter(Boolean);
                  
                  parts.forEach(part => {
                    if (part.startsWith('核心主题') || part.startsWith('Topic')) {
                      const label = isZh ? '核心主题' : 'TOPICS';
                      sections.push({ type: 'topic', text: part.replace(/^(核心主题|Topic)[：:]/, '').trim() || part });
                    } else if (part.startsWith('枢纽') || part.startsWith('Hub')) {
                      sections.push({ type: 'hub', text: part.replace(/^(枢纽|Hub)[：:]/, '').trim() || part });
                    } else if (part.startsWith('建议') || part.startsWith('Advice')) {
                      sections.push({ type: 'advice', text: part.replace(/^(建议|Advice)[：:]/, '').trim() || part });
                    } else if (sections.length === 0) {
                      sections.push({ type: 'topic', text: part });
                    } else {
                      // Append to last section
                      sections[sections.length - 1].text += ' ' + part;
                    }
                  });

                  const labels = {
                    topic: isZh ? '核心主题' : 'TOPIC',
                    hub: isZh ? '枢纽' : 'HUB',
                    advice: isZh ? '建议' : 'ADVICE',
                  };

                  const typeClasses = {
                    topic: 'kg-ai-section-label--topic',
                    hub: 'kg-ai-section-label--hub',
                    advice: 'kg-ai-section-label--advice',
                  };

                  return sections.map((section, i) => (
                    <div key={i} className="kg-ai-section">
                      <span className={`kg-ai-section-label ${typeClasses[section.type]}`}>
                        {labels[section.type]}
                      </span>
                      <span className="kg-ai-section-text">{section.text}</span>
                    </div>
                  ));
                })()}
              </div>
            )}
          </div>
        </div>
      )}

      {/* Main HUD Controls (Upgraded Island Bar Layout) */}
      <div className={`kg-hud kg-bottom-panel ${hudCollapsed ? 'kg-bottom-panel--collapsed' : ''}`}>
        <div role="button" tabIndex={0} onKeyDown={activateOnKey}
          className="kg-hud-toggle"
          onClick={() => setHudCollapsed(prev => !prev)}
        >
          <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
            <svg
              width={10} height={10} viewBox="0 0 24 24"
              fill="none" stroke="currentColor" strokeWidth="2.5" strokeLinecap="round" strokeLinejoin="round"
              style={{
                transition: 'transform 0.25s ease',
                transform: hudCollapsed ? 'rotate(-90deg)' : 'rotate(0deg)',
              }}
            >
              <polyline points="6 9 12 15 18 9" />
            </svg>
            <span className="kg-hud-toggle-label">
              {isZh ? '图谱控制' : 'Graph Controls'}
            </span>
          </div>
        </div>

        <div ref={hudBodyRef} className={`kg-hud-body ${hudCollapsed ? 'kg-hud-body--collapsed' : ''}`}>
          <div className="kg-island-main-row">
            {/* Left: Compact Stats Capsule */}
            <div
              className="kg-stat-capsule"
              title={isZh ? `笔记 ${rawGraphData.nodes.length} 篇 · 双链 ${linkCount} 条 · 语义 ${semanticCount} 条` : `${rawGraphData.nodes.length} notes, ${linkCount} links, ${semanticCount} semantic links`}
            >
              <span className="kg-stat-dot kg-stat-dot--notes" />
              <span>{rawGraphData.nodes.length}</span>
              <span className="kg-stat-sep">/</span>
              <span className="kg-stat-dot kg-stat-dot--links" />
              <span>{linkCount}</span>
              <span className="kg-stat-sep">/</span>
              <span className="kg-stat-dot kg-stat-dot--semantic" />
              <span>{semanticCount}</span>
            </div>

            {/* Center: current cluster. The full list lives in a popover so the
                bar width no longer grows with the number of clusters. */}
            <div className="kg-cluster-select">
              <div
                ref={clusterBtnRef}
                className={`kg-cluster-trigger ${showClusterPicker ? 'active' : ''}`}
                role="button"
                tabIndex={0}
                aria-haspopup="true"
                aria-expanded={showClusterPicker}
                onClick={() => setShowClusterPicker(p => !p)}
                onKeyDown={(e) => {
                  if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); setShowClusterPicker(p => !p); }
                }}
                title={activeCluster ? activeCluster.label : (isZh ? '选择知识聚类' : 'Select a cluster')}
              >
                <span
                  className="kg-legend-dot"
                  style={{ background: activeCluster ? activeCluster.color : 'var(--kg-text-muted)', width: 6, height: 6 }}
                />
                <span className="kg-cluster-trigger-label">
                  {activeCluster ? activeCluster.label : (isZh ? '全库' : 'All notes')}
                </span>
                <span className="kg-cluster-trigger-count">
                  {activeCluster ? activeCluster.node_count : clusterCount}
                </span>
                <svg
                  width="8" height="8" viewBox="0 0 24 24" fill="none"
                  stroke="currentColor" strokeWidth="3" aria-hidden="true"
                  style={{ transition: 'transform 180ms ease', transform: showClusterPicker ? 'rotate(180deg)' : 'none' }}
                >
                  <polyline points="6 9 12 15 18 9" />
                </svg>
              </div>

              {showClusterPicker && (
                <div ref={clusterPopoverRef} className="kg-cluster-popover">
                  <div className="kg-cluster-popover-head">
                    <span>{isZh ? '知识聚类' : 'Clusters'}</span>
                    <span className="kg-cluster-popover-count">{clusterCount}</span>
                  </div>
                  <div className="kg-cluster-grid">
                    <button
                      type="button"
                      className={`kg-cluster-option ${selectedCluster === null ? 'active' : ''}`}
                      onClick={() => {
                        handleFilterSwitch(() => { setSelectedCluster(null); setAiSummary(null); });
                        setShowClusterPicker(false);
                      }}
                    >
                      <span className="kg-legend-dot" style={{ background: 'var(--kg-text-muted)', width: 6, height: 6 }} />
                      <span className="kg-cluster-option-label">{isZh ? '全库' : 'All notes'}</span>
                      <span className="kg-cluster-option-count">{rawGraphData.nodes.length}</span>
                    </button>
                    {(rawGraphData.clusters || []).map((cluster) => {
                      const isActive = selectedCluster === cluster.id;
                      return (
                        <button
                          type="button"
                          key={cluster.id}
                          className={`kg-cluster-option ${isActive ? 'active' : ''}`}
                          title={cluster.label}
                          style={isActive ? { borderColor: `${cluster.color}55`, color: cluster.color } : undefined}
                          onClick={() => {
                            handleFilterSwitch(() => {
                              setSelectedCluster(isActive ? null : cluster.id);
                              setAiSummary(null);
                            });
                            setShowClusterPicker(false);
                          }}
                        >
                          <span className="kg-legend-dot" style={{ background: cluster.color, width: 6, height: 6 }} />
                          <span className="kg-cluster-option-label">{cluster.label}</span>
                          <span className="kg-cluster-option-count">{cluster.node_count}</span>
                        </button>
                      );
                    })}
                  </div>
                </div>
              )}
            </div>

            {/* Right: Actions & Settings */}
            <div className="kg-island-actions">
              {/* AI insight. The scope is already shown by the cluster trigger to
                  the left, so the label no longer switches between two strings —
                  that only made the bar jitter as the selection changed. */}
              <button
                className="kg-ai-explain-btn"
                onClick={handleExplainCluster}
                disabled={isSummarizing}
                title={activeCluster
                  ? (isZh ? `解读聚类「${activeCluster.label}」` : `Explain cluster "${activeCluster.label}"`)
                  : (isZh ? '全局宏观图谱概览' : 'Whole-graph overview')}
              >
                <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2.5" className={isSummarizing ? 'spin' : ''} aria-hidden="true">
                  <path d="M12 2v2M12 20v2M4.93 4.93l1.41 1.41M17.66 17.66l1.41 1.41M2 12h2M20 12h2M6.34 17.66l-1.41 1.41M19.07 4.93l-1.41 1.41"/>
                </svg>
                <span>{isZh ? 'AI 洞察' : 'AI Insights'}</span>
              </button>

              {/* Settings Trigger Icon */}
              <div role="button" tabIndex={0} onKeyDown={activateOnKey}
                ref={settingsBtnRef}
                className={`kg-settings-trigger ${showSettings ? 'active' : ''}`}
                onClick={() => setShowSettings(p => !p)}
                title={isZh ? '图谱配置与图例' : 'Graph Settings & Legend'}
              >
                <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2.2" strokeLinecap="round" strokeLinejoin="round">
                  <circle cx="12" cy="12" r="3"/>
                  <path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 0 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 0 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 0 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 0 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z"/>
                </svg>
              </div>
            </div>
          </div>

          {/* Render the clean tabbed popover settings */}
          {showSettings && (
            <div ref={settingsPopoverRef} className="kg-settings-popover">
              {/* Tab Header */}
              <div className="kg-settings-tabs">
                <button
                  className={`kg-settings-tab-btn ${activeSettingsTab === 'filter' ? 'active' : ''}`}
                  onClick={() => setActiveSettingsTab('filter')}
                >
                  {isZh ? '过滤与视图' : 'Filters'}
                </button>
                <button
                  className={`kg-settings-tab-btn ${activeSettingsTab === 'legend' ? 'active' : ''}`}
                  onClick={() => setActiveSettingsTab('legend')}
                >
                  {isZh ? '图例' : 'Legend'}
                </button>
                <button
                  className={`kg-settings-tab-btn ${activeSettingsTab === 'forces' ? 'active' : ''}`}
                  onClick={() => setActiveSettingsTab('forces')}
                >
                  {isZh ? '力学' : 'Physics'}
                </button>
              </div>

              {/* Tab 1: Filters & View */}
              {activeSettingsTab === 'filter' && (
                <div className="kg-settings-tab-content">
                  {/* Local graph toggle */}
                  <div className="kg-settings-section">
                    <div className="kg-panel-row" style={{ justifyContent: 'space-between', alignItems: 'center' }}>
                      <span className="kg-settings-section-label" style={{ margin: 0 }}>{isZh ? '局部图谱 (Local Mode)' : 'Local Graph'}</span>
                      <button
                        className={`kg-toggle-switch ${isLocalMode ? 'active' : ''}`}
                        onClick={() => {
                          const next = !isLocalMode;
                          setIsLocalMode(next);
                          if (next) {
                            setFocusNodeId(state.currentFile || rawGraphData.nodes[0]?.id || null);
                          }
                          handleFilterSwitch(() => {});
                        }}
                        aria-label="Local Graph Mode"
                        role="switch"
                        aria-checked={isLocalMode}
                      >
                        <span className="kg-toggle-thumb" />
                      </button>
                    </div>
                    {isLocalMode && (
                      <div style={{ display: 'flex', alignItems: 'center', gap: 6, marginTop: 8 }}>
                        <span className="kg-depth-label-sm">{isZh ? '深度' : 'Depth'}</span>
                        {[1, 2, 3].map(d => (
                          <span
                            key={d}
                            className={`kg-chip kg-depth-chip-sm ${localDepth === d ? 'active kg-chip-active-canvas' : ''}`}
                            style={localDepth !== d ? { minWidth: 22 } : undefined}
                            onClick={() => { setLocalDepth(d); handleFilterSwitch(() => {}); }}
                          >
                            {d}
                          </span>
                        ))}
                        {focusNodeId && (
                          <span className="kg-focus-label-sm" title={focusNodeId} style={{ marginLeft: 4 }}>
                            <svg width="8" height="8" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2.5"><circle cx="12" cy="12" r="10"/><circle cx="12" cy="12" r="3"/></svg>
                            {(focusNodeId.replace(/\\/g, '/').split('/').pop()?.replace(/\.md$/, '') || focusNodeId)}
                          </span>
                        )}
                      </div>
                    )}
                  </div>

                  {/* AI Semantic Slider */}
                  <div className="kg-settings-section">
                    <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
                      <span className="kg-settings-section-label">{isZh ? '语义相似度阈值' : 'Semantic Similarity'}</span>
                      <span className="kg-force-slider-val">{Math.round(semanticThreshold * 100)}%</span>
                    </div>
                    {(() => {
                      const pct = ((semanticThreshold - 0.50) / 0.45) * 100;
                      return (
                        <input
                          type="range"
                          min="0.50"
                          max="0.95"
                          step="0.05"
                          value={semanticThreshold}
                          onChange={(e) => {
                            const val = parseFloat(e.target.value);
                            handleFilterSwitch(() => setSemanticThreshold(val));
                          }}
                          className="kg-slider"
                          style={{ ['--kg-slider-pct' as string]: `${pct}%` }}
                        />
                      );
                    })()}
                  </div>

                  {/* Relations filter */}
                  <div className="kg-settings-section">
                    <div className="kg-settings-section-label">{isZh ? '关系筛选' : 'Relations'}</div>
                    <div className="kg-panel-items" style={{ gap: 5 }}>
                      {relationFilterConfig.map((rf) => (
                        <span
                          key={rf.key}
                          className={`kg-chip kg-settings-chip ${relationFilter === rf.key ? 'active' : ''}`}
                          style={relationFilter === rf.key ? { background: `${rf.color}15`, border: `1px solid ${rf.color}35`, color: rf.color } : {}}
                          onClick={() => handleFilterSwitch(() => setRelationFilter(rf.key))}
                        >
                          {rf.key !== 'all' && <span className="kg-legend-dot" style={{ width: 5, height: 5, background: rf.color }} />}
                          {isZh ? rf.labelZh : rf.labelEn}
                        </span>
                      ))}
                    </div>
                  </div>

                  {/* Orphans filter */}
                  <div className="kg-settings-section">
                    <div className="kg-settings-section-label">{isZh ? '孤立节点' : 'Orphans'}</div>
                    <div className="kg-panel-items" style={{ gap: 6 }}>
                      <div role="button" tabIndex={0} onKeyDown={activateOnKey}
                        className={`kg-chip kg-settings-chip ${!hideOrphans ? 'active kg-chip-active-info' : ''}`}
                        onClick={() => handleFilterSwitch(() => setHideOrphans(false))}
                      >
                        {isZh ? '显示' : 'Show'}
                      </div>
                      <div role="button" tabIndex={0} onKeyDown={activateOnKey}
                        className={`kg-chip kg-settings-chip ${hideOrphans ? 'active kg-chip-active-danger' : ''}`}
                        onClick={() => handleFilterSwitch(() => setHideOrphans(true))}
                      >
                        {isZh ? '隐藏' : 'Hide'}
                      </div>
                    </div>
                  </div>
                </div>
              )}

              {/* Tab 2: Legend */}
              {activeSettingsTab === 'legend' && (
                <div className="kg-settings-tab-content">
                  <div className="kg-settings-section">
                    <div className="kg-settings-section-label">{isZh ? '笔记类型' : 'Note Types'}</div>
                    <div className="kg-panel-items" style={{ gap: 8 }}>
                      {METHODOLOGY_TYPES[state.methodology || 'generic'].map((type) => (
                        <span key={type} className="kg-legend-item">
                          <span className="kg-legend-dot" style={{ background: noteColors[type] }} />
                          <span className="kg-legend-text">{t(`type.${type}` as any)}</span>
                        </span>
                      ))}
                    </div>
                  </div>

                  <div className="kg-settings-section" style={{ marginTop: 8 }}>
                    <div className="kg-settings-section-label">{isZh ? '连线关系' : 'Relation Edges'}</div>
                    <div className="kg-panel-items" style={{ gap: 8 }}>
                      <span className="kg-legend-item">
                        <span className="kg-legend-dot" style={{ background: relColor('wikilink') }} />
                        <span className="kg-legend-text">{isZh ? '双向链 (Wikilink)' : 'Wikilink'}</span>
                      </span>
                      <span className="kg-legend-item">
                        <span className="kg-legend-dot" style={{ background: relColor('semantic') }} />
                        <span className="kg-legend-text">{isZh ? '语义边 (Semantic)' : 'Semantic'}</span>
                      </span>
                      <span className="kg-legend-item">
                        <span className="kg-legend-dot" style={{ background: relColor('supports') }} />
                        <span className="kg-legend-text">{isZh ? '支撑/论据 (Supports)' : 'Supports'}</span>
                      </span>
                      <span className="kg-legend-item">
                        <span className="kg-legend-dot" style={{ background: relColor('contradicts') }} />
                        <span className="kg-legend-text">{isZh ? '矛盾/冲突 (Contradicts)' : 'Contradicts'}</span>
                      </span>
                    </div>
                  </div>
                </div>
              )}

              {/* Tab 3: Physics Forces */}
              {activeSettingsTab === 'forces' && (
                <div className="kg-settings-tab-content">
                  <div className="kg-settings-section">
                    <div className="kg-settings-section-label" style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
                      <span>{isZh ? '力学参数 (Forces)' : 'Force Parameters'}</span>
                      <button
                        className="btn btn-xs btn-ghost"
                        style={{ fontSize: 9, padding: '1px 6px' }}
                        onClick={() => {
                          setLocalCenterStrength(DEFAULT_FORCE_PARAMS.centerStrength);
                          setLocalChargeStrength(DEFAULT_FORCE_PARAMS.chargeStrength);
                          setLocalLinkStrength(DEFAULT_FORCE_PARAMS.linkStrength);
                          setLocalLinkDistance(DEFAULT_FORCE_PARAMS.linkDistance);
                          setForceParams(DEFAULT_FORCE_PARAMS);
                        }}
                      >
                        {isZh ? '重置默认' : 'Reset'}
                      </button>
                    </div>

                    {/* Center force */}
                    <div className="kg-force-slider-row">
                      <span className="kg-force-slider-label">{isZh ? '中心引力' : 'Center'}</span>
                      <input
                        type="range" min="0" max="0.2" step="0.005"
                        value={localCenterStrength}
                        onChange={(e) => {
                          const val = parseFloat(e.target.value);
                          setLocalCenterStrength(val);
                          updateParentParams({ centerStrength: val });
                        }}
                        className="kg-slider"
                        style={{ ['--kg-slider-pct' as string]: `${(localCenterStrength / 0.2) * 100}%` }}
                      />
                      <span className="kg-force-slider-val">{localCenterStrength.toFixed(3)}</span>
                    </div>

                    {/* Repel force */}
                    <div className="kg-force-slider-row">
                      <span className="kg-force-slider-label">{isZh ? '排斥力' : 'Repel'}</span>
                      <input
                        type="range" min="0" max="2500" step="50"
                        value={Math.abs(localChargeStrength)}
                        onChange={(e) => {
                          const val = parseFloat(e.target.value);
                          setLocalChargeStrength(-val);
                          updateParentParams({ chargeStrength: -val });
                        }}
                        className="kg-slider"
                        style={{ ['--kg-slider-pct' as string]: `${(Math.abs(localChargeStrength) / 2500) * 100}%` }}
                      />
                      <span className="kg-force-slider-val">{Math.abs(localChargeStrength)}</span>
                    </div>

                    {/* Link force */}
                    <div className="kg-force-slider-row">
                      <span className="kg-force-slider-label">{isZh ? '连线拉力' : 'Link'}</span>
                      <input
                        type="range" min="0" max="1.0" step="0.02"
                        value={localLinkStrength}
                        onChange={(e) => {
                          const val = parseFloat(e.target.value);
                          setLocalLinkStrength(val);
                          updateParentParams({ linkStrength: val });
                        }}
                        className="kg-slider"
                        style={{ ['--kg-slider-pct' as string]: `${localLinkStrength * 100}%` }}
                      />
                      <span className="kg-force-slider-val">{localLinkStrength.toFixed(2)}</span>
                    </div>

                    {/* Link distance */}
                    <div className="kg-force-slider-row">
                      <span className="kg-force-slider-label">{isZh ? '连线距离' : 'Distance'}</span>
                      <input
                        type="range" min="50" max="500" step="10"
                        value={localLinkDistance}
                        onChange={(e) => {
                          const val = parseFloat(e.target.value);
                          setLocalLinkDistance(val);
                          updateParentParams({ linkDistance: val });
                        }}
                        className="kg-slider"
                        style={{ ['--kg-slider-pct' as string]: `${((localLinkDistance - 50) / 450) * 100}%` }}
                      />
                      <span className="kg-force-slider-val">{localLinkDistance}</span>
                    </div>
                  </div>
                </div>
              )}
            </div>
          )}
        </div>
      </div>

      {/* Help Button — bottom-right */}
      <div className="kg-help-wrap">
        <button
          type="button"
          className={`kg-help-btn ${showHelp ? 'active' : ''}`}
          onClick={(e) => { e.stopPropagation(); setShowHelp(p => !p); }}
          onMouseDown={(e) => e.stopPropagation()}
          title={isZh ? '图谱说明' : 'Graph Guide'}
          aria-expanded={showHelp}
        >
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2.5" strokeLinecap="round" strokeLinejoin="round">
            <circle cx="12" cy="12" r="10"/><path d="M9.09 9a3 3 0 0 1 5.83 1c0 2-3 3-3 3"/><line x1="12" y1="17" x2="12.01" y2="17"/>
          </svg>
        </button>
        {showHelp && (
          <div role="button" tabIndex={0} onKeyDown={activateOnKey}
            className="kg-help-popover"
            onClick={(e) => e.stopPropagation()}
            onMouseDown={(e) => e.stopPropagation()}
          >
            <div className="kg-help-popover-title">
              {isZh ? '知识图谱说明' : 'Knowledge Graph Guide'}
            </div>
            <div className="kg-help-popover-body">
              <div><strong className="kg-help-term-notes">{isZh ? '笔记' : 'Notes'}</strong> — {isZh ? '图谱中显示的笔记卡片总数' : 'Total note cards shown in the graph'}</div>
              <div><strong className="kg-help-term-links">{isZh ? '连接' : 'Links'}</strong> — {isZh ? '笔记间的 Wikilink 连接数' : 'Wikilink connections between notes'}</div>
              <div><strong className="kg-help-term-semantic">{isZh ? '语义' : 'Semantic'}</strong> — {isZh ? 'AI 发现的语义关联数（余弦相似度 ≥ 阈值）' : 'AI-discovered semantic links (cosine similarity ≥ threshold)'}</div>
              <div className="kg-help-popover-section">
                <div><strong className="kg-help-term-size">{isZh ? '节点大小' : 'Node size'}</strong> — {isZh ? '由 PageRank 重要度决定，越大越重要' : 'Determined by PageRank importance — larger = more important'}</div>
              </div>
              <div>
                <strong className="kg-help-term-node">{isZh ? '节点颜色' : 'Node color'}</strong>
                {' — '}
                {isZh ? (
                  <>
                    按笔记类型着色（
                    {noteTypeLegend.map((type, i) => (
                      <span key={type}>
                        {i > 0 && '、'}
                        <span className="kg-help-inline" style={{ color: noteColors[type] }}>
                          {t(`type.${type}` as any)}
                        </span>
                      </span>
                    ))}
                    等），语义色相在深浅主题下保持一致
                  </>
                ) : (
                  <>
                    Colored by note type (
                    {noteTypeLegend.map((type, i) => (
                      <span key={type}>
                        {i > 0 && ', '}
                        <span className="kg-help-inline" style={{ color: noteColors[type] }}>
                          {t(`type.${type}` as any)}
                        </span>
                      </span>
                    ))}
                    , etc.); hues stay consistent across themes
                  </>
                )}
              </div>
              <div>
                <strong className="kg-help-term-edge">{isZh ? '连线颜色' : 'Edge color'}</strong>
                {' — '}
                {isZh ? (
                  <>
                    按关系类型着色（
                    <span className="kg-help-inline" style={{ color: relColor('wikilink') }}>链接</span>、
                    <span className="kg-help-inline" style={{ color: relColor('semantic') }}>语义</span>、
                    <span className="kg-help-inline" style={{ color: relColor('supports') }}>支持</span>、
                    <span className="kg-help-inline" style={{ color: relColor('contradicts') }}>矛盾</span>
                    等）；悬停时高亮
                  </>
                ) : (
                  <>
                    Colored by relation (
                    <span className="kg-help-inline" style={{ color: relColor('wikilink') }}>link</span>,{' '}
                    <span className="kg-help-inline" style={{ color: relColor('semantic') }}>semantic</span>,{' '}
                    <span className="kg-help-inline" style={{ color: relColor('supports') }}>supports</span>,{' '}
                    <span className="kg-help-inline" style={{ color: relColor('contradicts') }}>contradicts</span>
                    , etc.); highlighted on hover
                  </>
                )}
              </div>
              <div><strong className="kg-help-term-canvas">{isZh ? '画布主题' : 'Canvas theme'}</strong> — {t('graph.help.canvasTheme')}</div>
              <div><strong className="kg-help-term-cluster">{isZh ? '聚类标签' : 'Cluster labels'}</strong> — {isZh ? 'AI 自动将相关笔记分组，点击标签可筛选' : 'AI auto-groups related notes — click a label to filter'}</div>
              <div><strong className="kg-help-term-slider">{isZh ? '关联度滑块' : 'Similarity slider'}</strong> — {isZh ? '调整语义边的最低相似度，越高越严格' : 'Adjust minimum similarity for semantic edges — higher = stricter'}</div>
              <div><strong className="kg-help-term-orphan">{isZh ? '孤立节点' : 'Orphan nodes'}</strong> — {isZh ? '没有任何连接的笔记，可在设置中隐藏' : 'Notes with no connections — can be hidden in settings'}</div>
            </div>
            <button
              type="button"
              className="kg-help-popover-close"
              onClick={() => setShowHelp(false)}
            >
              {isZh ? '关闭' : 'Close'}
            </button>
          </div>
        )}
      </div>
    </>
  );
}
