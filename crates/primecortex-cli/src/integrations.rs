//! Curated MCP server catalog, GitHub integration, and guided interactive setup wizard
//! (`primecortex setup`, `primecortex github ...`, `primecortex mcp install|add|remove|list|catalog`).

use primecortex_provider::catalog::{
    CustomProviderSpec, PROVIDER_CATALOG, ProvidersConfig, WireKind, find_provider, mask_key,
};
use primecortex_tools::mcp_bridge::config::{
    Exposure, McpConfig, McpServerConfig, McpTransport, ProtocolMode,
};
use serde::Serialize;
use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

/// One curated MCP server preset that can be installed with a single command or click.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct McpPreset {
    pub id: &'static str,
    pub name: &'static str,
    pub category: &'static str,
    pub transport: &'static str,
    pub target: &'static str,
    pub args: &'static [&'static str],
    pub requires_token: bool,
    pub token_hint: &'static str,
    pub default_deferred: bool,
    pub description: &'static str,
}

/// Curated catalog of popular remote HTTP & local stdio MCP servers.
pub const MCP_PRESETS: &[McpPreset] = &[
    McpPreset {
        id: "github",
        name: "GitHub (Official Remote MCP)",
        category: "Code & Git",
        transport: "http",
        target: "https://api.githubcopilot.com/mcp/",
        args: &[],
        requires_token: true,
        token_hint: "GitHub Personal Access Token (ghp_... / github_pat_...)",
        default_deferred: true,
        description: "Issues, PRs, code search, reviews, repos, and GitHub Actions (zero local runtime).",
    },
    McpPreset {
        id: "context7",
        name: "Context7 Library Docs",
        category: "Docs",
        transport: "http",
        target: "https://mcp.context7.com/mcp",
        args: &[],
        requires_token: false,
        token_hint: "Optional Context7 API key",
        default_deferred: true,
        description: "Up-to-date official documentation & code examples for any library or SDK.",
    },
    McpPreset {
        id: "deepwiki",
        name: "DeepWiki Repo Intelligence",
        category: "Docs",
        transport: "http",
        target: "https://mcp.deepwiki.com/mcp",
        args: &[],
        requires_token: false,
        token_hint: "",
        default_deferred: true,
        description: "Ask architectural questions about any public GitHub repository.",
    },
    McpPreset {
        id: "playwright",
        name: "Playwright Browser Automation",
        category: "Browser",
        transport: "stdio",
        target: "npx",
        args: &["-y", "@playwright/mcp@latest"],
        requires_token: false,
        token_hint: "",
        default_deferred: true,
        description: "Drive a real browser (navigate, click, fill forms, accessibility snapshots).",
    },
    McpPreset {
        id: "filesystem",
        name: "Filesystem MCP",
        category: "Workspace",
        transport: "stdio",
        target: "npx",
        args: &["-y", "@modelcontextprotocol/server-filesystem", "."],
        requires_token: false,
        token_hint: "",
        default_deferred: true,
        description: "Scoped file operations over an external directory.",
    },
    McpPreset {
        id: "fetch",
        name: "Web Fetch MCP",
        category: "Web",
        transport: "stdio",
        target: "uvx",
        args: &["mcp-server-fetch"],
        requires_token: false,
        token_hint: "",
        default_deferred: true,
        description: "Fetch and convert web pages to clean markdown.",
    },
    McpPreset {
        id: "postgres",
        name: "PostgreSQL MCP",
        category: "Data",
        transport: "stdio",
        target: "npx",
        args: &[
            "-y",
            "@modelcontextprotocol/server-postgres",
            "$DATABASE_URL",
        ],
        requires_token: false,
        token_hint: "Set DATABASE_URL env var or pass connection string",
        default_deferred: true,
        description: "Read-only schema inspection and SQL queries against PostgreSQL.",
    },
    McpPreset {
        id: "sqlite",
        name: "SQLite MCP",
        category: "Data",
        transport: "stdio",
        target: "uvx",
        args: &["mcp-server-sqlite", "--db-path", "./data.db"],
        requires_token: false,
        token_hint: "",
        default_deferred: true,
        description: "Query and inspect local SQLite databases.",
    },
    McpPreset {
        id: "memory",
        name: "Knowledge Graph Memory MCP",
        category: "Memory",
        transport: "stdio",
        target: "npx",
        args: &["-y", "@modelcontextprotocol/server-memory"],
        requires_token: false,
        token_hint: "",
        default_deferred: true,
        description: "External entity/relation graph MCP server.",
    },
    McpPreset {
        id: "brave-search",
        name: "Brave Web Search",
        category: "Web",
        transport: "stdio",
        target: "npx",
        args: &["-y", "@modelcontextprotocol/server-brave-search"],
        requires_token: true,
        token_hint: "BRAVE_API_KEY",
        default_deferred: true,
        description: "Live web and local search via Brave Search API.",
    },
    McpPreset {
        id: "linear",
        name: "Linear Issues",
        category: "Productivity",
        transport: "http",
        target: "https://mcp.linear.app/mcp",
        args: &[],
        requires_token: true,
        token_hint: "Linear API Key (lin_api_...)",
        default_deferred: true,
        description: "Create, triage, and update Linear issues and projects.",
    },
    McpPreset {
        id: "notion",
        name: "Notion Workspace",
        category: "Productivity",
        transport: "http",
        target: "https://mcp.notion.com/mcp",
        args: &[],
        requires_token: true,
        token_hint: "Notion Integration Token (ntn_...)",
        default_deferred: true,
        description: "Search, read, and update Notion pages and databases.",
    },
];

/// Look up a curated MCP preset by slug.
#[must_use]
pub fn find_mcp_preset(id: &str) -> Option<&'static McpPreset> {
    let needle = id.trim().to_ascii_lowercase();
    MCP_PRESETS.iter().find(|p| p.id == needle)
}

/// Path to `<data-dir>/mcp.toml`.
#[must_use]
pub fn mcp_toml_path(data_dir: &Path) -> PathBuf {
    data_dir.join("mcp.toml")
}

/// Path to `<data-dir>/github.token` (`0600` on Unix).
#[must_use]
pub fn github_token_path(data_dir: &Path) -> PathBuf {
    data_dir.join("github.token")
}

/// Load `<data-dir>/mcp.toml` or return an empty config when absent.
pub fn load_mcp_config(data_dir: &Path) -> anyhow::Result<McpConfig> {
    let path = mcp_toml_path(data_dir);
    if !path.exists() {
        return Ok(McpConfig::default());
    }
    let raw = std::fs::read_to_string(&path)?;
    McpConfig::from_toml(&raw).map_err(|e| anyhow::anyhow!("{e}"))
}

/// Persist `<data-dir>/mcp.toml` atomically with `0600` permissions on Unix.
pub fn save_mcp_config(data_dir: &Path, cfg: &McpConfig) -> anyhow::Result<PathBuf> {
    cfg.validate().map_err(|e| anyhow::anyhow!("{e}"))?;
    std::fs::create_dir_all(data_dir)?;
    let path = mcp_toml_path(data_dir);
    let body = toml::to_string_pretty(cfg)?;
    write_secret_file(&path, body.as_bytes())?;
    Ok(path)
}

fn write_secret_file(path: &Path, content: &[u8]) -> anyhow::Result<()> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("secret");
    let tmp = path.with_file_name(format!(".{file_name}.tmp.{}.{nanos}", std::process::id()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(content)?;
        f.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&tmp, content)?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Install a curated MCP preset into `<data-dir>/mcp.toml`.
pub fn install_mcp_preset(
    data_dir: &Path,
    preset_id: &str,
    token: Option<&str>,
    deferred_override: Option<bool>,
) -> anyhow::Result<McpServerConfig> {
    let preset = find_mcp_preset(preset_id)
        .ok_or_else(|| anyhow::anyhow!("unknown MCP preset `{preset_id}`"))?;
    let mut cfg = load_mcp_config(data_dir)?;
    let token_clean = token.map(str::trim).filter(|s| !s.is_empty());
    let exposure = if deferred_override.unwrap_or(preset.default_deferred) {
        Exposure::Deferred
    } else {
        Exposure::Direct
    };
    let mut env = HashMap::new();
    let (command, transport, args) = if preset.transport == "http" {
        (
            String::new(),
            McpTransport::Http {
                url: preset.target.to_owned(),
                auth_header: token_clean.map(ToOwned::to_owned),
                headers: HashMap::new(),
            },
            Vec::new(),
        )
    } else {
        if preset.id == "brave-search"
            && let Some(tok) = token_clean
        {
            env.insert("BRAVE_API_KEY".to_owned(), tok.to_owned());
        }
        (
            preset.target.to_owned(),
            McpTransport::Stdio,
            preset.args.iter().map(|s| (*s).to_owned()).collect(),
        )
    };
    let server = McpServerConfig {
        name: preset.id.to_owned(),
        command,
        transport,
        args,
        env,
        exposure,
        mode: ProtocolMode::Auto,
        trusted: false,
        tools: HashMap::new(),
        output_token_limit: None,
    };
    cfg.servers.insert(server.name.clone(), server.clone());
    save_mcp_config(data_dir, &cfg)?;
    Ok(server)
}

/// Add a custom HTTP or stdio MCP server into `<data-dir>/mcp.toml`.
pub fn add_custom_mcp(
    data_dir: &Path,
    name: &str,
    target: &str,
    extra_args: Vec<String>,
    auth_header: Option<String>,
    deferred: bool,
) -> anyhow::Result<McpServerConfig> {
    let slug: String = name
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if slug.is_empty() {
        anyhow::bail!("MCP server name must not be empty");
    }
    let target = target.trim();
    if target.is_empty() {
        anyhow::bail!("MCP server URL or command must not be empty");
    }
    let is_http = target.starts_with("http://") || target.starts_with("https://");
    let auth = auth_header
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let (command, transport, args) = if is_http {
        (
            String::new(),
            McpTransport::Http {
                url: target.to_owned(),
                auth_header: auth,
                headers: HashMap::new(),
            },
            Vec::new(),
        )
    } else {
        let mut parts = target.split_whitespace();
        let cmd = parts.next().unwrap_or("").to_owned();
        let mut argv: Vec<String> = parts.map(ToOwned::to_owned).collect();
        argv.extend(extra_args);
        (cmd, McpTransport::Stdio, argv)
    };
    let server = McpServerConfig {
        name: slug.clone(),
        command,
        transport,
        args,
        env: HashMap::new(),
        exposure: if deferred {
            Exposure::Deferred
        } else {
            Exposure::Direct
        },
        mode: ProtocolMode::Auto,
        trusted: false,
        tools: HashMap::new(),
        output_token_limit: None,
    };
    let mut cfg = load_mcp_config(data_dir)?;
    cfg.servers.insert(slug, server.clone());
    save_mcp_config(data_dir, &cfg)?;
    Ok(server)
}

/// Remove a configured MCP server from `<data-dir>/mcp.toml`.
pub fn remove_mcp_server(data_dir: &Path, name: &str) -> anyhow::Result<bool> {
    let mut cfg = load_mcp_config(data_dir)?;
    let removed = cfg.servers.remove(name.trim()).is_some();
    if removed {
        save_mcp_config(data_dir, &cfg)?;
    }
    Ok(removed)
}

/// Safe, masked summary of a configured MCP server for API/UI display.
#[derive(Debug, Clone, Serialize)]
pub struct McpServerSummary {
    pub name: String,
    pub transport: String,
    pub target: String,
    pub args: Vec<String>,
    pub exposure: String,
    pub has_auth: bool,
    pub auth_preview: String,
}

/// Summarize all configured MCP servers with secrets masked.
pub fn list_mcp_summaries(data_dir: &Path) -> anyhow::Result<Vec<McpServerSummary>> {
    let cfg = load_mcp_config(data_dir)?;
    let mut items: Vec<McpServerSummary> = cfg
        .servers
        .values()
        .map(|s| match &s.transport {
            McpTransport::Http {
                url,
                auth_header,
                headers,
            } => McpServerSummary {
                name: s.name.clone(),
                transport: "http".to_owned(),
                target: url.clone(),
                args: Vec::new(),
                exposure: s.exposure.as_str().to_owned(),
                has_auth: auth_header.as_ref().is_some_and(|a| !a.is_empty())
                    || !headers.is_empty(),
                auth_preview: auth_header
                    .as_deref()
                    .filter(|a| !a.is_empty())
                    .map(mask_key)
                    .unwrap_or_else(|| {
                        if headers.is_empty() {
                            String::new()
                        } else {
                            format!("{} header(s)", headers.len())
                        }
                    }),
            },
            McpTransport::Stdio => McpServerSummary {
                name: s.name.clone(),
                transport: "stdio".to_owned(),
                target: s.command.clone(),
                args: s.args.clone(),
                exposure: s.exposure.as_str().to_owned(),
                has_auth: !s.env.is_empty(),
                auth_preview: if s.env.is_empty() {
                    String::new()
                } else {
                    format!("{} env", s.env.len())
                },
            },
        })
        .collect();
    items.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(items)
}

/// Status snapshot for GitHub harness integration.
#[derive(Debug, Clone, Serialize)]
pub struct GitHubStatus {
    pub connected: bool,
    pub source: String,
    pub token_preview: String,
    pub mcp_enabled: bool,
    pub gh_cli_available: bool,
}

/// Detect an ambient GitHub token from env (`GITHUB_TOKEN`/`GH_TOKEN`) or `gh auth token`.
#[must_use]
pub fn detect_ambient_github_token() -> Option<(String, &'static str)> {
    for var in ["GITHUB_TOKEN", "GH_TOKEN"] {
        if let Ok(v) = std::env::var(var) {
            let t = v.trim().to_owned();
            if !t.is_empty() {
                return Some((t, var));
            }
        }
    }
    if let Ok(out) = std::process::Command::new("gh")
        .args(["auth", "token"])
        .output()
        && out.status.success()
    {
        let t = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if !t.is_empty() {
            return Some((t, "gh cli"));
        }
    }
    None
}

/// Inspect current GitHub integration status without network calls.
#[must_use]
pub fn github_status(data_dir: &Path) -> GitHubStatus {
    let gh_cli_available = std::process::Command::new("gh")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    let mcp_enabled = load_mcp_config(data_dir)
        .ok()
        .is_some_and(|c| c.servers.contains_key("github"));
    let tok_path = github_token_path(data_dir);
    if let Ok(raw) = std::fs::read_to_string(&tok_path) {
        let t = raw.trim();
        if !t.is_empty() {
            return GitHubStatus {
                connected: true,
                source: "saved".to_owned(),
                token_preview: mask_key(t),
                mcp_enabled,
                gh_cli_available,
            };
        }
    }
    if let Some((tok, src)) = detect_ambient_github_token() {
        return GitHubStatus {
            connected: true,
            source: src.to_owned(),
            token_preview: mask_key(&tok),
            mcp_enabled,
            gh_cli_available,
        };
    }
    GitHubStatus {
        connected: false,
        source: "none".to_owned(),
        token_preview: String::new(),
        mcp_enabled,
        gh_cli_available,
    }
}

/// Connect GitHub to the harness: saves token (`0600`) and wires the official remote GitHub MCP.
pub fn connect_github(data_dir: &Path, token: &str, direct: bool) -> anyhow::Result<GitHubStatus> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        anyhow::bail!("GitHub token must not be empty");
    }
    std::fs::create_dir_all(data_dir)?;
    write_secret_file(&github_token_path(data_dir), trimmed.as_bytes())?;
    let _ = install_mcp_preset(data_dir, "github", Some(trimmed), Some(!direct))?;
    Ok(github_status(data_dir))
}

/// Disconnect GitHub: removes saved token and removes `github` entry from `mcp.toml`.
pub fn disconnect_github(data_dir: &Path) -> anyhow::Result<()> {
    let p = github_token_path(data_dir);
    if p.exists() {
        let _ = std::fs::remove_file(p);
    }
    let _ = remove_mcp_server(data_dir, "github")?;
    Ok(())
}

/// Interactive 4-step guided setup wizard (`primecortex setup` / `primecortex onboard`).
pub fn run_setup_wizard(data_dir: &Path) -> anyhow::Result<()> {
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let mut stdout = io::stdout();

    writeln!(stdout, "\n◆ PrimeCortex Guided Setup")?;
    writeln!(stdout, "  Data directory: {}\n", data_dir.display())?;

    // Step 1: Provider
    writeln!(stdout, "Step 1/4 — LLM Provider")?;
    let quick_providers = [
        ("anthropic", "Anthropic Claude"),
        ("openai", "OpenAI GPT / o-series"),
        ("openrouter", "OpenRouter (all models, one key)"),
        ("google", "Google Gemini"),
        ("ollama", "Ollama (local, no key needed)"),
        ("custom", "Custom OpenAI / Anthropic / Gemini URL"),
    ];
    for (i, (id, label)) in quick_providers.iter().enumerate() {
        writeln!(stdout, "  [{}] {:<12} — {label}", i + 1, id)?;
    }
    let choice = prompt_line(
        &mut reader,
        &mut stdout,
        "Choose 1-6, enter any of 28 provider slugs, or press Enter to keep current: ",
    )?;
    if !choice.is_empty() {
        let mut pcfg = ProvidersConfig::load(data_dir).unwrap_or_default();
        let resolved_id = match choice.as_str() {
            "1" => "anthropic",
            "2" => "openai",
            "3" => "openrouter",
            "4" => "google",
            "5" => "ollama",
            "6" => "custom",
            other => other,
        };
        if resolved_id == "custom" {
            let slug = prompt_line(
                &mut reader,
                &mut stdout,
                "  Custom provider slug (e.g. my-proxy): ",
            )?;
            let url = prompt_line(
                &mut reader,
                &mut stdout,
                "  Base URL (e.g. http://127.0.0.1:8000/v1): ",
            )?;
            let model = prompt_line(&mut reader, &mut stdout, "  Default model ID: ")?;
            let key = prompt_line(
                &mut reader,
                &mut stdout,
                "  API key (optional for local servers): ",
            )?;
            if !slug.is_empty() && !url.is_empty() && !model.is_empty() {
                pcfg.save_custom_provider(
                    CustomProviderSpec {
                        id: slug.clone(),
                        name: slug.clone(),
                        wire: WireKind::ChatCompletions,
                        base_url: url,
                        api_key: key,
                        default_model: model,
                        enabled: true,
                        allowed_models: None,
                        only_discovered: false,
                    },
                    true,
                )
                .map_err(|e| anyhow::anyhow!("{e}"))?;
                pcfg.save(data_dir).map_err(|e| anyhow::anyhow!("{e}"))?;
                writeln!(stdout, "  ✓ Connected custom provider `{slug}`.")?;
            }
        } else if let Some(spec) = find_provider(resolved_id) {
            let key = if spec.key_optional {
                prompt_line(
                    &mut reader,
                    &mut stdout,
                    &format!("  API key for {} (optional, Enter to skip): ", spec.name),
                )?
            } else {
                prompt_line(
                    &mut reader,
                    &mut stdout,
                    &format!("  API key for {}: ", spec.name),
                )?
            };
            let model_in = prompt_line(
                &mut reader,
                &mut stdout,
                &format!("  Model [default: {}]: ", spec.default_model),
            )?;
            let model = if model_in.is_empty() {
                spec.default_model.to_owned()
            } else {
                model_in
            };
            let _ = pcfg.connect_provider(spec.id, key, None, Some(model.clone()), true);
            pcfg.save(data_dir).map_err(|e| anyhow::anyhow!("{e}"))?;
            writeln!(stdout, "  ✓ Connected {} (model: {model}).", spec.name)?;
        } else {
            writeln!(
                stdout,
                "  ! Unknown provider `{resolved_id}` (run `primecortex providers list` for all {}).",
                PROVIDER_CATALOG.len()
            )?;
        }
    }

    // Step 2: GitHub
    writeln!(
        stdout,
        "\nStep 2/4 — GitHub Integration (Repos, Issues, PRs, Actions)"
    )?;
    let ambient = detect_ambient_github_token();
    if let Some((tok, src)) = &ambient {
        let yn = prompt_line(
            &mut reader,
            &mut stdout,
            &format!(
                "  Detected GitHub token via {src} ({}). Connect GitHub MCP? [Y/n]: ",
                mask_key(tok)
            ),
        )?;
        if yn.is_empty() || yn.eq_ignore_ascii_case("y") || yn.eq_ignore_ascii_case("yes") {
            connect_github(data_dir, tok, false)?;
            writeln!(stdout, "  ✓ Connected GitHub Official Remote MCP.")?;
        }
    } else {
        let tok = prompt_line(
            &mut reader,
            &mut stdout,
            "  Paste GitHub PAT (ghp_.../github_pat_...) to enable GitHub MCP, or Enter to skip: ",
        )?;
        if !tok.is_empty() {
            connect_github(data_dir, &tok, false)?;
            writeln!(
                stdout,
                "  ✓ Saved GitHub token (0600) & enabled GitHub Remote MCP."
            )?;
        }
    }

    // Step 3: MCP Presets
    writeln!(
        stdout,
        "\nStep 3/4 — MCP Servers (pick numbers separated by commas, e.g. 2,3)"
    )?;
    for (i, p) in MCP_PRESETS.iter().enumerate() {
        writeln!(
            stdout,
            "  [{:>2}] {:<13} ({:<5}) — {}",
            i + 1,
            p.id,
            p.transport,
            p.description
        )?;
    }
    let picks = prompt_line(
        &mut reader,
        &mut stdout,
        "  Presets to install (e.g. 2,3,4) or Enter to skip: ",
    )?;
    for part in picks.split(|c: char| c == ',' || c.is_whitespace()) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let preset = part
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .and_then(|idx| MCP_PRESETS.get(idx))
            .or_else(|| find_mcp_preset(part));
        if let Some(p) = preset {
            let tok = if p.requires_token {
                let t = prompt_line(
                    &mut reader,
                    &mut stdout,
                    &format!("    Token for {} ({}): ", p.name, p.token_hint),
                )?;
                if t.is_empty() { None } else { Some(t) }
            } else {
                None
            };
            install_mcp_preset(data_dir, p.id, tok.as_deref(), None)?;
            writeln!(stdout, "  ✓ Installed MCP preset `{}`.", p.id)?;
        }
    }

    // Step 4: Theme & Ready summary
    writeln!(stdout, "\nStep 4/4 — Theme")?;
    let themes = [
        "copper-graphite",
        "tokyo-night",
        "catppuccin-mocha",
        "gruvbox-dark",
        "monochrome",
    ];
    for (i, t) in themes.iter().enumerate() {
        writeln!(stdout, "  [{}] {t}", i + 1)?;
    }
    let t_in = prompt_line(&mut reader, &mut stdout, "  Choose 1-5 [default: 1]: ")?;
    if let Ok(n) = t_in.parse::<usize>()
        && let Some(slug) = n.checked_sub(1).and_then(|i| themes.get(i))
    {
        let mut pcfg = ProvidersConfig::load(data_dir).unwrap_or_default();
        pcfg.theme = Some((*slug).to_owned());
        pcfg.save(data_dir).map_err(|e| anyhow::anyhow!("{e}"))?;
        writeln!(stdout, "  ✓ Theme set to `{slug}`.")?;
    }

    let mcps = list_mcp_summaries(data_dir).unwrap_or_default();
    writeln!(stdout, "\n✓ Setup complete!")?;
    writeln!(stdout, "  Configured MCP servers: {}", mcps.len())?;
    writeln!(stdout, "  Next steps:")?;
    writeln!(
        stdout,
        "    primecortex           — launch Terminal UI (TUI)"
    )?;
    writeln!(
        stdout,
        "    primecortex web       — launch Web Dashboard on :8765"
    )?;
    writeln!(
        stdout,
        "    primecortex mcp tools — verify connected MCP tools"
    )?;
    writeln!(
        stdout,
        "    primecortex doctor    — offline health & config check\n"
    )?;
    Ok(())
}

fn prompt_line<R: BufRead, W: Write>(
    reader: &mut R,
    out: &mut W,
    prompt: &str,
) -> anyhow::Result<String> {
    write!(out, "{prompt}")?;
    out.flush()?;
    let mut line = String::new();
    let _ = reader.read_line(&mut line)?;
    Ok(line.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_preset_custom_and_github_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "pc-integrations-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        // Install curated remote preset (Context7)
        let c7 = install_mcp_preset(&dir, "context7", None, None).expect("install context7");
        assert_eq!(c7.name, "context7");
        assert!(matches!(c7.transport, McpTransport::Http { .. }));

        // Connect GitHub (writes 0600 token + installs github MCP)
        let gh = connect_github(&dir, "ghp_example_token_123456", false).expect("connect gh");
        assert!(gh.connected);
        assert!(gh.mcp_enabled);
        assert_eq!(gh.source, "saved");
        assert!(!gh.token_preview.contains("123456"));

        // Add custom stdio MCP
        let custom = add_custom_mcp(
            &dir,
            "My Local Tool",
            "npx -y some-mcp-server",
            vec!["--flag".to_owned()],
            None,
            true,
        )
        .expect("add custom");
        assert_eq!(custom.name, "my-local-tool");
        assert_eq!(custom.command, "npx");

        let list = list_mcp_summaries(&dir).expect("list");
        assert_eq!(list.len(), 3);
        // Secrets must be masked in summaries
        let gh_row = list
            .iter()
            .find(|s| s.name == "github")
            .expect("github row");
        assert!(gh_row.has_auth);
        assert!(!gh_row.auth_preview.contains("123456"));

        // Remove & disconnect
        assert!(remove_mcp_server(&dir, "context7").expect("remove"));
        disconnect_github(&dir).expect("disconnect");
        let after = list_mcp_summaries(&dir).expect("list after");
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].name, "my-local-tool");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn secret_files_are_created_atomically_with_0600_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "pc-integrations-perms-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        connect_github(&dir, "ghp_secret_perm_check_999", false).expect("connect");
        let tok_mode = std::fs::metadata(github_token_path(&dir))
            .expect("tok meta")
            .permissions()
            .mode()
            & 0o777;
        let mcp_mode = std::fs::metadata(mcp_toml_path(&dir))
            .expect("mcp meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(tok_mode, 0o600, "github.token must be 0600");
        assert_eq!(mcp_mode, 0o600, "mcp.toml must be 0600");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn all_12_mcp_presets_install_validate_and_custom_http_masks_auth() {
        let dir = std::env::temp_dir().join(format!(
            "pc-integrations-presets-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        assert_eq!(MCP_PRESETS.len(), 12);
        for p in MCP_PRESETS {
            let tok = if p.requires_token {
                Some("tok_test_value_abcdef")
            } else {
                None
            };
            let srv = install_mcp_preset(&dir, p.id, tok, None).expect("install preset");
            assert_eq!(srv.name, p.id);
        }
        let custom = add_custom_mcp(
            &dir,
            "My HTTP API!",
            "https://mcp.example.test/rpc",
            vec![],
            Some("bearer_secret_987654".to_owned()),
            false,
        )
        .expect("custom http");
        assert_eq!(custom.name, "my-http-api-");
        assert_eq!(custom.transport.as_str(), "http");

        let summaries = list_mcp_summaries(&dir).expect("summaries");
        assert_eq!(summaries.len(), 13);
        let row = summaries
            .iter()
            .find(|s| s.name == "my-http-api-")
            .expect("custom row");
        assert!(row.has_auth);
        assert!(!row.auth_preview.contains("987654"));

        // Invalid inputs fail honestly.
        assert!(install_mcp_preset(&dir, "nonexistent-preset", None, None).is_err());
        assert!(add_custom_mcp(&dir, "", "https://x", vec![], None, false).is_err());
        assert!(add_custom_mcp(&dir, "valid", "", vec![], None, false).is_err());
        assert!(!remove_mcp_server(&dir, "not-installed").expect("remove missing"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
