// Extracted verbatim from web/index.html (T6 split); see ../README.md.
import { APPROVAL_LABELS, renderApprovalMode } from "./approval-mode.js";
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
  },
};

function applyLanguage(lang) {
  const code = I18N[lang] ? lang : "en";
  setCurrentLang(code);
  const t = I18N[code];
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
  if (code === "de") {
    setText(".nav-section-label span:first-child", "Chats");
    if ($("session-filter")) $("session-filter").placeholder = "Chats filtern...";
    setText("#health-pill", "Bereit");
    setText("#compact-btn", "Komprimieren");
    setText("#fork-btn", "Abzweigen");
  } else if (code === "en") {
    setText(".nav-section-label span:first-child", "Threads");
    if ($("session-filter")) $("session-filter").placeholder = "Filter threads...";
    setText("#health-pill", "Ready");
    setText("#compact-btn", "Compact");
    setText("#fork-btn", "Fork");
  }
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
    if (cfg.theme) {
      try { applyWebTheme(cfg.theme); } catch (e) {}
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
export { I18N, applyLanguage, syncHarnessConfig };
