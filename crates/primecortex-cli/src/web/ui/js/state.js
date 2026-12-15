// Extracted verbatim from web/index.html (T6 split); see ../README.md.
// Shared mutable UI state (single source of truth across ES modules).
// Extracted verbatim from the monolith's top-level `let` bindings; modules
// import the bindings and mutate them through the exported setters below
// (ES-module imports are read-only live bindings).
const $ = (id) => document.getElementById(id);
const transcript = $("transcript");

let currentId = null;
let sessionsCache = [];
let busy = false;
let currentView = "chat";
let lastWorkspaceView = "files";
let lastSettingsView = "general-settings";
let inspTab = "git";
let currentReasoningLevel = "high";
let activeReasoningLevels = [];
let userPickedTheme = null;
let currentApprovalMode = "ask";
let currentLang = "en";
let lastHarnessRev = -1;
let activeProviderId = "";
let activeModelId = "";
let editingAllowedModels = [];
let mpSelectedIdx = -1;
let picker = $("mention-picker");
let promptEl = $("prompt");
let openToolCards = new Map();
let pendingAttachments = [];
let inboxItemsCache = [];
let nativePluginsCache = [];
let oauthFamiliesCache = [];
let nativePluginFilterCat = "All";
let canvasArtifactsCache = [];
let workspaceFiles = [];
let selectedWorkspaceFile = "";
let mcpPresetFilter = "all";
let mcpLastPresets = [];
let mcpLastServers = [];
let activeTermId = null;
let termWs = null;
let termPollTimer = null;
let termHistory = [];
let termHistoryIdx = -1;
let activeBrowserId = null;
let browserWs = null;
let activeSplitTab = "newtab";
let splitBrowserWs = null;
let splitBrowserId = null;
let splitNaturalW = 1280;
let splitNaturalH = 800;
let splitCursorHideTimer = null;
let splitResizeDebounce = null;
let splitBannerHideTimer = null;
let splitWsAutoRetryTimer = null;
let splitCanvasDecoding = false;
let splitCanvasQueuedBuf = null;
let splitBrowserLaunching = false;
// Module-level caches that were top-level `let` in the monolith but are only
// assigned (never rebound) by their owning module.
let provOnlyConfigured = localStorage.getItem("pc_prov_only_configured") === "1";
let modelTierMode = localStorage.getItem("pc_model_tier") || "latest"; // "latest" | "all"
const providersCache = [];

// Setters: the only legal way to rebind a shared `let` across modules.
export function setCurrentId(v) { currentId = v; }
export function setSessionsCache(v) { sessionsCache = v; }
export function setBusy(v) { busy = v; }
export function setPromptEl(v) { promptEl = v; }
export function setPicker(v) { picker = v; }
export function setOpenToolCards(v) { openToolCards = v; }
export function setActiveProviderId(v) { activeProviderId = v; }
export function setActiveModelId(v) { activeModelId = v; }
export function setEditingAllowedModels(v) { editingAllowedModels = v; }
export function setUserPickedTheme(v) { userPickedTheme = v; }
export function setCurrentApprovalMode(v) { currentApprovalMode = v; }
export function setCurrentReasoningLevel(v) { currentReasoningLevel = v; }
export function setActiveReasoningLevels(v) { activeReasoningLevels = v; }
export function setInspTab(v) { inspTab = v; }
export function setCurrentLang(v) { currentLang = v; }
export function setLastHarnessRev(v) { lastHarnessRev = v; }
export function setCurrentView(v) { currentView = v; }
export function setLastWorkspaceView(v) { lastWorkspaceView = v; }
export function setLastSettingsView(v) { lastSettingsView = v; }
export function setMpSelectedIdx(v) { mpSelectedIdx = v; }
export function setSplitBrowserLaunching(v) { splitBrowserLaunching = v; }
export function setActiveTermId(v) { activeTermId = v; }
export function setTermWs(v) { termWs = v; }
export function setTermPollTimer(v) { termPollTimer = v; }
export function setTermHistory(v) { termHistory = v; }
export function setTermHistoryIdx(v) { termHistoryIdx = v; }
export function setActiveBrowserId(v) { activeBrowserId = v; }
export function setBrowserWs(v) { browserWs = v; }
export function setActiveSplitTab(v) { activeSplitTab = v; }
export function setSplitBrowserWs(v) { splitBrowserWs = v; }
export function setSplitBrowserId(v) { splitBrowserId = v; }
export function setSplitNaturalW(v) { splitNaturalW = v; }
export function setSplitNaturalH(v) { splitNaturalH = v; }
export function setSplitCursorHideTimer(v) { splitCursorHideTimer = v; }
export function setSplitResizeDebounce(v) { splitResizeDebounce = v; }
export function setSplitBannerHideTimer(v) { splitBannerHideTimer = v; }
export function setSplitWsAutoRetryTimer(v) { splitWsAutoRetryTimer = v; }
export function setSplitCanvasDecoding(v) { splitCanvasDecoding = v; }
export function setSplitCanvasQueuedBuf(v) { splitCanvasQueuedBuf = v; }
export function setPendingAttachments(v) { pendingAttachments = v; }
export function setInboxItemsCache(v) { inboxItemsCache = v; }
export function setNativePluginsCache(v) { nativePluginsCache = v; }
export function setOauthFamiliesCache(v) { oauthFamiliesCache = v; }
export function setNativePluginFilterCat(v) { nativePluginFilterCat = v; }
export function setCanvasArtifactsCache(v) { canvasArtifactsCache = v; }
export function setWorkspaceFiles(v) { workspaceFiles = v; }
export function setSelectedWorkspaceFile(v) { selectedWorkspaceFile = v; }
export function setMcpPresetFilter(v) { mcpPresetFilter = v; }
export function setMcpLastPresets(v) { mcpLastPresets = v; }
export function setMcpLastServers(v) { mcpLastServers = v; }
// Extra setters for the two localStorage-backed filter flags.
export function setProvOnlyConfigured(v) { provOnlyConfigured = v; }
export function setModelTierMode(v) { modelTierMode = v; }
export { $, transcript, providersCache, currentId, sessionsCache, busy, promptEl, picker, openToolCards, activeProviderId, activeModelId, editingAllowedModels, provOnlyConfigured, modelTierMode, userPickedTheme, currentApprovalMode, currentReasoningLevel, activeReasoningLevels, inspTab, currentLang, lastHarnessRev, currentView, lastWorkspaceView, lastSettingsView, mpSelectedIdx, splitBrowserLaunching, activeTermId, termWs, termPollTimer, termHistory, termHistoryIdx, activeBrowserId, browserWs, activeSplitTab, splitBrowserWs, splitBrowserId, splitNaturalW, splitNaturalH, splitCursorHideTimer, splitResizeDebounce, splitBannerHideTimer, splitWsAutoRetryTimer, splitCanvasDecoding, splitCanvasQueuedBuf, pendingAttachments, inboxItemsCache, nativePluginsCache, oauthFamiliesCache, nativePluginFilterCat, canvasArtifactsCache, workspaceFiles, selectedWorkspaceFile, mcpPresetFilter, mcpLastPresets, mcpLastServers };

// Hook slots replacing cross-module function rebinding (split-tabs and
// split-mirror in the monolith reassigned functions declared elsewhere).
let _syncSplitBrowserHook = null;
export function setSyncSplitBrowserHook(fn) { _syncSplitBrowserHook = fn; }
export function getSyncSplitBrowserHook() { return _syncSplitBrowserHook; }
let _termRenderHook = null;
export function wrapTermRender(fn) { _termRenderHook = fn; }
export function runTermRenderHook() { if (_termRenderHook) _termRenderHook(); }
