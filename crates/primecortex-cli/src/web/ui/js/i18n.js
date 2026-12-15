// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { APPROVAL_LABELS, renderApprovalMode } from "./approval-mode.js";
import { syncEffortUi } from "./effort.js";
import { STRINGS_SETTINGS } from "./i18n-strings-settings.js";
import { STRINGS_DYN_A } from "./i18n-strings-dyn-a.js";
import { STRINGS_DYN_B } from "./i18n-strings-dyn-b.js";
import { STRINGS_VIEWS_A } from "./i18n-strings-views-a.js";
import { STRINGS_VIEWS_B } from "./i18n-strings-views-b.js";
import { renderSessionsList } from "./sessions.js";
import { $, currentApprovalMode, currentLang, lastHarnessRev, setCurrentLang, setLastHarnessRev, splitBrowserId } from "./state.js";
import { applyWebTheme } from "./themes.js";

// ---- International Multi-Language i18n (EN / DE / FR / ES / JA / ZH) + Live Harness Sync ----
const I18N = {
  en: {
    new_chat: "New chat", live_browser: "Browser", plugins: "Plugins", search: "Search",
    routines: "Routines", subagents: "Subagents", hero: "What would you like to work on?",
    prompt_ph: "Describe a task, @ to reference files, or / for commands...",
    ask: "Ask approval", ask_desc: "Ask before file edits, shell, browser & external actions.",
    workspace: "Workspace Auto", workspace_desc: "Auto-approve local files, Git, Vault & Canvas; ask for shell/browser.",
    full_auto: "Unrestricted access", full_auto_desc: "All tools, browser & shell run immediately without pausing.",
    tab_browser: "Browser", tab_terminal: "Terminal", tab_canvas: "Page", tab_files: "Git & Files", tab_new: "+ New Tab",
    newtab_ph: "Search files or enter a URL...", open_label: "Open",
    tile_browser: "Browser", tile_terminal: "Terminal", tile_canvas: "Page / Slides", tile_files: "Git & Files",
    browser_empty_title: "",
    browser_empty_hint: "…",
    browser_launch_btn: "",
    url_ph: "https://www.google.com",
    mode_chat: "Chat", mode_workspace: "Workspace", mode_settings: "Settings",
    threads_label: "Threads", filter_ph: "Filter threads...", ready: "Ready",
    compact: "Compact", fork: "Fork", trace_btn: "Trace", back_chat: "Back to Chat",
    ws_head: "Workspace", ws_files: "Files & Git Diff", ws_terminal: "Terminal (PTY)",
    ws_browser: "Browser", ws_teams: "Subagents & Teams", ws_memory: "Memory & Vault",
    ws_skills: "Skills", ws_routines: "Routines & Cron",
    set_head: "Settings", set_general: "General", set_providers: "Models & Providers",
    set_plugins: "Native Plugins", set_mcp: "MCP Servers (Optional)", set_audit: "Audit & Policy",
    set_assistants: "Remote & Devices",
    mp_search_ph: "Search models or providers…", mp_manage: "Manage providers & API keys",
    mp_custom_ph: "Enter a custom model ID…", mp_use: "Use",
  },
  de: {
    new_chat: "Neuer Chat", live_browser: "Browser", plugins: "Plugins", search: "Suche",
    routines: "Routinen", subagents: "Subagenten", hero: "Woran möchtest du arbeiten?",
    prompt_ph: "Beschreibe eine Aufgabe, @ für Dateien oder / für Befehle...",
    ask: "Genehmigung fragen", ask_desc: "Fragt vor Datei-Änderungen, Shell, Browser & externen Aktionen.",
    workspace: "Workspace Auto", workspace_desc: "Dateien, lokales Git, Vault & Canvas automatisch — Shell/Browser fragen.",
    full_auto: "Uneingeschränkter Zugriff", full_auto_desc: "Alle Tools, Browser & Shell laufen sofort ohne Pause durch.",
    tab_browser: "Browser", tab_terminal: "Terminal", tab_canvas: "Seite", tab_files: "Git & Dateien", tab_new: "+ Neuer Tab",
    newtab_ph: "Dateien suchen oder URL eingeben...", open_label: "Öffnen",
    tile_browser: "Browser", tile_terminal: "Terminal", tile_canvas: "Seite / Slides", tile_files: "Git & Dateien",
    browser_empty_title: "",
    browser_empty_hint: "…",
    browser_launch_btn: "",
    url_ph: "https://www.google.com",
    mode_chat: "Chat", mode_workspace: "Workspace", mode_settings: "Einstellungen",
    threads_label: "Chats", filter_ph: "Chats filtern...", ready: "Bereit",
    compact: "Komprimieren", fork: "Abzweigen", trace_btn: "Trace", back_chat: "Zurück zum Chat",
    ws_head: "Workspace", ws_files: "Dateien & Git-Diff", ws_terminal: "Terminal (PTY)",
    ws_browser: "Browser", ws_teams: "Subagenten & Teams", ws_memory: "Gedächtnis & Vault",
    ws_skills: "Skills", ws_routines: "Routinen & Cron",
    set_head: "Einstellungen", set_general: "Allgemein", set_providers: "Modelle & Provider",
    set_plugins: "Native Plugins", set_mcp: "MCP-Server (optional)", set_audit: "Audit & Richtlinien",
    set_assistants: "Remote & Geräte",
    mp_search_ph: "Modelle oder Provider suchen…", mp_manage: "Provider & API-Schlüssel verwalten",
    mp_custom_ph: "Eigene Modell-ID eingeben…", mp_use: "Nutzen",
  },
  fr: {
    new_chat: "Nouveau chat", live_browser: "Navigateur", plugins: "Plugins", search: "Rechercher",
    routines: "Routines", subagents: "Sous-agents", hero: "Sur quoi souhaitez-vous travailler ?",
    prompt_ph: "Décrivez une tâche, @ pour des fichiers ou / pour des commandes...",
    ask: "Demander approbation", ask_desc: "Demande avant les modifications, shell, navigateur et actions externes.",
    workspace: "Workspace Auto", workspace_desc: "Approuve fichiers, Git local, Vault & Canvas ; demande pour shell/navigateur.",
    full_auto: "Accès illimité", full_auto_desc: "Tous les outils, navigateur et shell s'exécutent immédiatement.",
    tab_browser: "Navigateur", tab_terminal: "Terminal", tab_canvas: "Page", tab_files: "Git & Fichiers", tab_new: "+ Onglet",
    newtab_ph: "Rechercher des fichiers ou saisir une URL...", open_label: "Ouvrir",
    tile_browser: "Navigateur", tile_terminal: "Terminal", tile_canvas: "Page / Slides", tile_files: "Git & Fichiers",
    browser_empty_title: "",
    browser_empty_hint: "…",
    browser_launch_btn: "",
    url_ph: "https://www.google.com",
    mode_chat: "Chat", mode_workspace: "Espace", mode_settings: "Paramètres",
    threads_label: "Conversations", filter_ph: "Filtrer les conversations...", ready: "Prêt",
    compact: "Compacter", fork: "Dupliquer", trace_btn: "Trace", back_chat: "Retour au chat",
    ws_head: "Workspace", ws_files: "Fichiers & diff Git", ws_terminal: "Terminal (PTY)",
    ws_browser: "Navigateur", ws_teams: "Sous-agents & équipes", ws_memory: "Mémoire & coffre",
    ws_skills: "Compétences", ws_routines: "Routines & cron",
    set_head: "Paramètres", set_general: "Général", set_providers: "Modèles & fournisseurs",
    set_plugins: "Plugins natifs", set_mcp: "Serveurs MCP (optionnel)", set_audit: "Audit & politique",
    set_assistants: "Distant & appareils",
    mp_search_ph: "Rechercher modèles ou fournisseurs…", mp_manage: "Gérer fournisseurs & clés API",
    mp_custom_ph: "Saisir un ID de modèle personnalisé…", mp_use: "Utiliser",
  },
  es: {
    new_chat: "Nuevo chat", live_browser: "Navegador", plugins: "Plugins", search: "Buscar",
    routines: "Rutinas", subagents: "Subagentes", hero: "¿En qué te gustaría trabajar?",
    prompt_ph: "Describe una tarea, @ para archivos o / para comandos...",
    ask: "Pedir aprobación", ask_desc: "Pregunta antes de editar archivos, shell, navegador y acciones externas.",
    workspace: "Workspace Auto", workspace_desc: "Aprueba archivos, Git local, Vault y Canvas; pregunta en shell/navegador.",
    full_auto: "Acceso sin restricciones", full_auto_desc: "Todas las herramientas, navegador y shell se ejecutan al instante.",
    tab_browser: "Navegador", tab_terminal: "Terminal", tab_canvas: "Página", tab_files: "Git y Archivos", tab_new: "+ Pestaña",
    newtab_ph: "Buscar archivos o introducir una URL...", open_label: "Abrir",
    tile_browser: "Navegador", tile_terminal: "Terminal", tile_canvas: "Página / Slides", tile_files: "Git y Archivos",
    browser_empty_title: "",
    browser_empty_hint: "…",
    browser_launch_btn: "",
    url_ph: "https://www.google.com",
    mode_chat: "Chat", mode_workspace: "Workspace", mode_settings: "Ajustes",
    threads_label: "Chats", filter_ph: "Filtrar chats...", ready: "Listo",
    compact: "Compactar", fork: "Bifurcar", trace_btn: "Traza", back_chat: "Volver al chat",
    ws_head: "Workspace", ws_files: "Archivos y diff de Git", ws_terminal: "Terminal (PTY)",
    ws_browser: "Navegador", ws_teams: "Subagentes y equipos", ws_memory: "Memoria y Vault",
    ws_skills: "Habilidades", ws_routines: "Rutinas y cron",
    set_head: "Ajustes", set_general: "General", set_providers: "Modelos y proveedores",
    set_plugins: "Plugins nativos", set_mcp: "Servidores MCP (opcional)", set_audit: "Auditoría y políticas",
    set_assistants: "Remoto y dispositivos",
    mp_search_ph: "Buscar modelos o proveedores…", mp_manage: "Gestionar proveedores y claves API",
    mp_custom_ph: "Ingresa un ID de modelo personalizado…", mp_use: "Usar",
  },
  ja: {
    new_chat: "新しいチャット", live_browser: "ブラウザ", plugins: "プラグイン", search: "検索",
    routines: "ルーチン", subagents: "サブエージェント", hero: "何に取り組みますか？",
    prompt_ph: "タスクを入力、@でファイル参照、/でコマンド...",
    ask: "承認を確認", ask_desc: "ファイル編集・シェル・ブラウザ実行前に確認します。",
    workspace: "ワークスペース自動", workspace_desc: "ローカルファイル・Git・Vaultは自動承認、シェル/ブラウザは確認。",
    full_auto: "無制限アクセス", full_auto_desc: "すべてのツール・ブラウザ・シェルを即座に実行します。",
    tab_browser: "ブラウザ", tab_terminal: "ターミナル", tab_canvas: "ページ", tab_files: "Git & ファイル", tab_new: "+ 新規タブ",
    newtab_ph: "ファイル検索またはURLを入力...", open_label: "開く",
    tile_browser: "ブラウザ", tile_terminal: "ターミナル", tile_canvas: "ページ / スライド", tile_files: "Git & ファイル",
    browser_empty_title: "",
    browser_empty_hint: "…",
    browser_launch_btn: "",
    url_ph: "https://www.google.com",
    mode_chat: "チャット", mode_workspace: "ワークスペース", mode_settings: "設定",
    threads_label: "スレッド", filter_ph: "スレッドを絞り込む...", ready: "準備完了",
    compact: "圧縮", fork: "分岐", trace_btn: "トレース", back_chat: "チャットに戻る",
    ws_head: "ワークスペース", ws_files: "ファイル & Git差分", ws_terminal: "ターミナル (PTY)",
    ws_browser: "ブラウザ", ws_teams: "サブエージェント & チーム", ws_memory: "メモリー & Vault",
    ws_skills: "スキル", ws_routines: "ルーチン & Cron",
    set_head: "設定", set_general: "一般", set_providers: "モデル & プロバイダー",
    set_plugins: "ネイティブプラグイン", set_mcp: "MCPサーバー（任意）", set_audit: "監査 & ポリシー",
    set_assistants: "リモート & デバイス",
    mp_search_ph: "モデルやプロバイダーを検索…", mp_manage: "プロバイダーとAPIキーを管理",
    mp_custom_ph: "カスタムモデルIDを入力…", mp_use: "使う",
  },
  zh: {
    new_chat: "新对话", live_browser: "浏览器", plugins: "插件", search: "搜索",
    routines: "定时任务", subagents: "子代理", hero: "今天想做点什么？",
    prompt_ph: "描述任务，@ 引用文件，或 / 输入命令...",
    ask: "询问批准", ask_desc: "文件编辑、终端、浏览器及外部操作前询问。",
    workspace: "工作区自动", workspace_desc: "本地文件、Git、Vault 和画布自动执行；终端/浏览器询问。",
    full_auto: "无限制访问", full_auto_desc: "所有工具、浏览器与终端立即执行不暂停。",
    tab_browser: "浏览器", tab_terminal: "终端", tab_canvas: "页面", tab_files: "Git 与文件", tab_new: "+ 新标签页",
    newtab_ph: "搜索文件或输入网址...", open_label: "打开",
    tile_browser: "浏览器", tile_terminal: "终端", tile_canvas: "页面 / 演示", tile_files: "Git 与文件",
    browser_empty_title: "",
    browser_empty_hint: "…",
    browser_launch_btn: "",
    url_ph: "https://www.google.com",
    mode_chat: "对话", mode_workspace: "工作区", mode_settings: "设置",
    threads_label: "对话", filter_ph: "筛选对话...", ready: "就绪",
    compact: "压缩", fork: "分支", trace_btn: "追踪", back_chat: "返回对话",
    ws_head: "工作区", ws_files: "文件与 Git 差异", ws_terminal: "终端 (PTY)",
    ws_browser: "浏览器", ws_teams: "子代理与团队", ws_memory: "记忆与保险库",
    ws_skills: "技能", ws_routines: "定时任务与 Cron",
    set_head: "设置", set_general: "通用", set_providers: "模型与提供商",
    set_plugins: "原生插件", set_mcp: "MCP 服务器（可选）", set_audit: "审计与策略",
    set_assistants: "远程与设备",
    mp_search_ph: "搜索模型或提供商…", mp_manage: "管理提供商与 API 密钥",
    mp_custom_ph: "输入自定义模型 ID…", mp_use: "使用",
  },
};

// Catalogs in i18n-strings-*.js carry en/de/fr for every data-i18n key
// and every dynamic t() string (F2). es/ja/zh fall back to en per key.
for (const part of [STRINGS_SETTINGS, STRINGS_VIEWS_A, STRINGS_VIEWS_B, STRINGS_DYN_A, STRINGS_DYN_B]) {
  for (const lang of ["en", "de", "fr"]) Object.assign(I18N[lang], part[lang]);
}

/** Catalog lookup for dynamic strings: current language, then en. */
function t(key, ...args) {
  const map = I18N[currentLang] || {};
  let s = map[key] ?? I18N.en[key] ?? key;
  args.forEach((a, i) => { s = s.replaceAll(`{${i}}`, String(a)); });
  return s;
}

function applyLanguage(lang) {
  const code = I18N[lang] ? lang : "en";
  setCurrentLang(code);
  const t = I18N[code];
  const tt = (key) => t[key] ?? I18N.en[key] ?? key;
  if ($("lang-select")) $("lang-select").value = code;
  document.documentElement.lang = code;
  const setText = (sel, txt) => { const el = document.querySelector(sel); if (el) el.textContent = txt; };
  setText("#new-session span", t.new_chat);
  setText("#open-split-browser-rail span", t.live_browser);
  setText('.drawer [data-view="plugins"] span:first-of-type', t.plugins);
  setText("#focus-search span", t.search);
  setText('.drawer [data-view="routines"] span', t.routines);
  setText('.drawer [data-view="teams"] span', t.subagents);
  setText("#empty-hero h2", t.hero);
  if ($("prompt")) $("prompt").placeholder = t.prompt_ph;
  setText('.mode-tab[data-mode="chat"]', t.mode_chat);
  setText('.mode-tab[data-mode="workspace"]', t.mode_workspace);
  setText('.mode-tab[data-mode="settings"]', t.mode_settings);
  setText('[data-approval-mode="ask"] .approval-opt-title', t.ask);
  setText('[data-approval-mode="ask"] .approval-opt-desc', t.ask_desc);
  setText('[data-approval-mode="workspace"] .approval-opt-title', t.workspace);
  setText('[data-approval-mode="workspace"] .approval-opt-desc', t.workspace_desc);
  setText('[data-approval-mode="full_auto"] .approval-opt-title', t.full_auto);
  setText('[data-approval-mode="full_auto"] .approval-opt-desc', t.full_auto_desc);
  APPROVAL_LABELS.ask = t.ask;
  APPROVAL_LABELS.workspace = t.workspace;
  APPROVAL_LABELS.full_auto = t.full_auto;
  renderApprovalMode(currentApprovalMode);
  if (!splitBrowserId) setText("#split-browser-tab-title", t.tab_browser);
  setText('[data-split-tab="terminal"] span', t.tab_terminal);
  setText('[data-split-tab="canvas"] span', t.tab_canvas);
  setText('[data-split-tab="files"] span', t.tab_files);
  setText('[data-split-tab="newtab"] span', t.tab_new);
  if ($("newtab-search-input")) $("newtab-search-input").placeholder = t.newtab_ph;
  setText('[data-newtab-open="browser"] span', t.tile_browser);
  setText('[data-newtab-open="terminal"] span', t.tile_terminal);
  setText('[data-newtab-open="canvas"] span', t.tile_canvas);
  setText('[data-newtab-open="files"] span', t.tile_files);
  setText("#split-browser-empty > div:first-child", t.browser_empty_title);
  if ($("split-browser-hint") && splitBrowserId === null) $("split-browser-hint").textContent = t.browser_empty_hint;
  setText("#split-b-empty-launch", t.browser_launch_btn);
  if ($("split-b-url")) $("split-b-url").placeholder = t.url_ph;
  // Every shell label goes through the table for every language, so a
  // switch never leaves a mixed-language sidebar, topbar, subnav, or
  // composer behind (the old de/en-only branch stranded fr/es/ja/zh).
  setText(".nav-section-label span:first-child", t.threads_label);
  if ($("session-filter")) $("session-filter").placeholder = t.filter_ph;
  setText("#health-pill", t.ready);
  setText("#compact-btn", t.compact);
  setText("#fork-btn", t.fork);
  setText("#otel-btn", t.trace_btn);
  const setTrailingText = (el, txt) => {
    if (!el) return;
    for (const node of el.childNodes) {
      if (node.nodeType === 3 && node.textContent.trim()) { node.nodeValue = txt; return; }
    }
    el.textContent = txt;
  };
  document.querySelectorAll(".subnav-back").forEach((el) => setTrailingText(el, t.back_chat));
  setText("#subnav-workspace .subnav-head", t.ws_head);
  setText('#subnav-workspace .subnav-btn[data-view="files"]', t.ws_files);
  setText('#subnav-workspace .subnav-btn[data-view="terminal"]', t.ws_terminal);
  setText('#subnav-workspace .subnav-btn[data-view="browser"]', t.ws_browser);
  setText('#subnav-workspace .subnav-btn[data-view="teams"]', t.ws_teams);
  setText('#subnav-workspace .subnav-btn[data-view="memory"]', t.ws_memory);
  setText('#subnav-workspace .subnav-btn[data-view="skills"]', t.ws_skills);
  setText('#subnav-workspace .subnav-btn[data-view="routines"]', t.ws_routines);
  setText("#subnav-settings .subnav-head", t.set_head);
  setText('#subnav-settings .subnav-btn[data-view="general-settings"]', t.set_general);
  setText('#subnav-settings .subnav-btn[data-view="providers"]', t.set_providers);
  setText('#subnav-settings .subnav-btn[data-view="plugins"]', t.set_plugins);
  setText('#subnav-settings .subnav-btn[data-view="mcp"]', t.set_mcp);
  setText('#subnav-settings .subnav-btn[data-view="audit"]', t.set_audit);
  setText('#subnav-settings .subnav-btn[data-view="assistants"]', t.set_assistants);
  if ($("mp-search-input")) $("mp-search-input").placeholder = t.mp_search_ph;
  if ($("mp-custom-input")) $("mp-custom-input").placeholder = t.mp_custom_ph;
  setText("#mp-manage-providers-btn span:first-child", t.mp_manage);
  const mpUseBtn = document.querySelector("#mp-custom-form button[type=\"submit\"]");
  if (mpUseBtn) mpUseBtn.textContent = t.mp_use;
  // Generic catalog pass (F2): every data-i18n/data-i18n-ph/-title/-aria
  // element in the static shell. Mixed-content elements keep their
  // children: only the first text node is replaced.
  document.querySelectorAll("[data-i18n]").forEach((el) => {
    const v = tt(el.dataset.i18n);
    if (!el.children.length) { el.textContent = v; return; }
    for (const node of el.childNodes) {
      if (node.nodeType === 3 && node.textContent.trim()) { node.nodeValue = v; return; }
    }
  });
  document.querySelectorAll("[data-i18n-ph]").forEach((el) => { el.placeholder = tt(el.dataset.i18nPh); });
  document.querySelectorAll("[data-i18n-title]").forEach((el) => { el.title = tt(el.dataset.i18nTitle); });
  document.querySelectorAll("[data-i18n-aria]").forEach((el) => { el.setAttribute("aria-label", tt(el.dataset.i18nAria)); });
  // Rows and chips rendered earlier keep the old language until
  // re-rendered; refresh them now so a switch leaves nothing behind.
  renderSessionsList();
  syncEffortUi();
}

async function syncHarnessConfig(initial = false) {
  try {
    const res = await fetch("/api/harness");
    if (!res.ok) return;
    const d = await res.json();
    const cfg = d.config;
    if (!cfg) return;
    if (!initial && cfg.revision === lastHarnessRev) return;
    setLastHarnessRev(cfg.revision);
    if (cfg.language && cfg.language !== currentLang) applyLanguage(cfg.language);
    else if (initial) applyLanguage(cfg.language || "en");
    if (cfg.theme && !initial) {
      // Live agent preset change (harness.set_ui): treat as a preset
      // pick and persist into the unified settings store. Initial load
      // is owned by /api/settings via js/themes.js.
      try { applyWebTheme(cfg.theme, { persist: true }); } catch (e) {}
    }
  } catch (e) {
    if (initial) applyLanguage("en");
  }
}
$("lang-select")?.addEventListener("change", async () => {
  const lang = $("lang-select").value;
  applyLanguage(lang);
  try {
    await fetch("/api/harness", {
      method: "POST", headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ language: lang }),
    });
  } catch (e) {}
});
// Poll harness config so agent self-customization (`harness.set_ui`) updates UI live!
setInterval(() => syncHarnessConfig(false), 3500);
export { I18N, applyLanguage, syncHarnessConfig, t };
