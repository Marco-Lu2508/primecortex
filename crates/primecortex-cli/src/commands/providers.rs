//! `providers`/`connect` and `oauth` subcommands.

use super::*;

pub(crate) fn cmd_providers(args: &[String], direct_connect: bool) -> anyhow::Result<()> {
    use std::io::IsTerminal;
    let (sub, rest): (&str, &[String]) = if direct_connect {
        ("connect", args)
    } else {
        let s = args.first().map(String::as_str).unwrap_or("list");
        let r: &[String] = if args.is_empty() { &[] } else { &args[1..] };
        (s, r)
    };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    let mut cfg = ProvidersConfig::load(&dir).map_err(|e| anyhow::anyhow!("{e}"))?;
    match sub {
        "list" | "catalog" => {
            for c in cfg.custom_providers.values() {
                let active = if cfg.active_provider.as_deref() == Some(c.id.as_str()) {
                    "*"
                } else {
                    " "
                };
                println!(
                    "{active} {:<16} {:<24} [custom   ] wire={:<16} model={} url={}",
                    c.id,
                    c.name,
                    c.wire.as_str(),
                    c.default_model,
                    c.base_url
                );
            }
            use std::io::Write;
            let mut out = std::io::stdout().lock();
            for spec in PROVIDER_CATALOG {
                let status = cfg.status_label(spec);
                let active = if cfg.active_provider.as_deref() == Some(spec.id) {
                    "*"
                } else {
                    " "
                };
                let key_preview = cfg
                    .effective_key(spec)
                    .map(|k| format!(" key={}", mask_key(&k)))
                    .unwrap_or_default();
                if let Err(e) = writeln!(
                    out,
                    "{active} {:<16} {:<24} [{:<9}] wire={:<16} model={}{}",
                    spec.id,
                    spec.name,
                    status,
                    spec.wire.as_str(),
                    cfg.effective_model(spec),
                    key_preview
                ) {
                    if e.kind() == std::io::ErrorKind::BrokenPipe {
                        return Ok(());
                    }
                    return Err(e.into());
                }
            }
            Ok(())
        }
        "connect" => {
            let Some(id) = flags.common.positional.first() else {
                eprintln!(
                    "usage: primecortex providers connect <id> [--base-url URL] [--model M]\n\
                     run `primecortex providers list` for all supported IDs (or use Ctrl-P in `primecortex`)."
                );
                std::process::exit(2);
            };
            let Some(spec) = find_provider(id) else {
                eprintln!("unknown provider `{id}` — run `primecortex providers list`");
                std::process::exit(2);
            };
            let key = if let Some(inline_key) = flags.common.positional.get(1) {
                inline_key.clone()
            } else if spec.key_optional {
                String::new()
            } else if std::io::stdin().is_terminal() {
                eprint!(
                    "API key for {} ({}; leave blank to keep existing/env): ",
                    spec.name, spec.env_var
                );
                use std::io::Write;
                let _ = std::io::stderr().flush();
                // CLI-19: no echo for the key on a TTY.
                let mut stdin = std::io::stdin().lock();
                primecortex_cli::read_secret_line_from(&mut stdin)?
                    .trim()
                    .to_owned()
            } else {
                let mut stdin = std::io::stdin().lock();
                primecortex_cli::read_secret_line_from(&mut stdin)?
                    .trim()
                    .to_owned()
            };
            cfg.connect_provider(
                spec.id,
                key.clone(),
                flags.cmd.base_url.clone(),
                flags.common.model.clone(),
                true,
            )
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            let path = cfg.save(&dir).map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "connected `{}` (model={}, saved 0600 at {})",
                spec.id,
                cfg.effective_model(spec),
                path.display()
            );
            Ok(())
        }
        "connect-custom" => {
            let Some(slug) = flags.common.positional.first() else {
                eprintln!(
                    "usage: primecortex providers connect-custom <slug> <base_url> [api_key] [--model M] [--base-url URL]"
                );
                std::process::exit(2);
            };
            let base_url = flags
                .cmd
                .base_url
                .clone()
                .or_else(|| flags.common.positional.get(1).cloned())
                .unwrap_or_default();
            if base_url.trim().is_empty() {
                eprintln!("connect-custom requires <base_url> or --base-url URL");
                std::process::exit(2);
            }
            let api_key = flags.common.positional.get(2).cloned().unwrap_or_default();
            let model = flags
                .common
                .model
                .clone()
                .unwrap_or_else(|| "default".to_owned());
            let wire_str = flags
                .common
                .positional
                .get(3)
                .map(String::as_str)
                .unwrap_or("chat_completions");
            let wire = match wire_str {
                "responses" => primecortex_provider::catalog::WireKind::Responses,
                "messages" => primecortex_provider::catalog::WireKind::Messages,
                "gemini" => primecortex_provider::catalog::WireKind::Gemini,
                "vertex" => primecortex_provider::catalog::WireKind::Vertex,
                "azure_foundry" | "foundry" | "azure" => {
                    primecortex_provider::catalog::WireKind::AzureFoundry
                }
                _ => primecortex_provider::catalog::WireKind::ChatCompletions,
            };
            cfg.save_custom_provider(
                primecortex_provider::catalog::CustomProviderSpec {
                    id: slug.clone(),
                    name: slug.clone(),
                    wire,
                    base_url,
                    api_key,
                    default_model: model.clone(),
                    enabled: true,
                    allowed_models: None,
                    only_discovered: false,
                },
                true,
            )
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            let path = cfg.save(&dir).map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "connected custom provider `{slug}` (model={model}, saved 0600 at {})",
                path.display()
            );
            Ok(())
        }
        "use" => {
            let Some(id) = flags.common.positional.first() else {
                eprintln!("usage: primecortex providers use <id> [--model M]");
                std::process::exit(2);
            };
            let slug_norm = id.trim().to_ascii_lowercase();
            if let Some(custom) = cfg.custom_providers.get(&slug_norm).cloned() {
                cfg.active_provider = Some(custom.id.clone());
                cfg.active_model = Some(
                    flags
                        .common
                        .model
                        .clone()
                        .unwrap_or_else(|| custom.default_model.clone()),
                );
                cfg.save(&dir).map_err(|e| anyhow::anyhow!("{e}"))?;
                println!(
                    "active provider set to custom `{}` (model={})",
                    custom.id,
                    cfg.active_model.as_deref().unwrap_or(&custom.default_model)
                );
                return Ok(());
            }
            let Some(spec) = find_provider(id) else {
                eprintln!("unknown provider `{id}`");
                std::process::exit(2);
            };
            cfg.active_provider = Some(spec.id.to_owned());
            if let Some(m) = &flags.common.model {
                cfg.active_model = Some(m.clone());
            } else if cfg.active_model.is_none() {
                cfg.active_model = Some(cfg.effective_model(spec));
            }
            cfg.save(&dir).map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "active provider set to `{}` (model={})",
                spec.id,
                cfg.effective_model(spec)
            );
            Ok(())
        }
        "remove" => {
            let Some(id) = flags.common.positional.first() else {
                eprintln!("usage: primecortex providers remove <id>");
                std::process::exit(2);
            };
            let removed = cfg.remove_provider(id);
            cfg.save(&dir).map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "{}",
                if removed {
                    format!("removed saved credentials for `{id}`")
                } else {
                    format!("no saved credentials for `{id}`")
                }
            );
            Ok(())
        }
        other => {
            eprintln!("unknown providers subcommand: {other}");
            std::process::exit(2);
        }
    }
}

/// Pending PKCE session file name inside the data dir (CLI-36):
/// `oauth start` persists its session (0600) so a later
/// `oauth start <provider> --code <code>` invocation can complete
/// the exchange — the flow no longer dead-ends at a printed URL.
pub(crate) const OAUTH_PENDING_FILE: &str = "oauth_pkce_pending.json";

/// Path of the pending PKCE session file for `dir`.
#[must_use]
pub(crate) fn oauth_pending_path(dir: &Path) -> PathBuf {
    dir.join(OAUTH_PENDING_FILE)
}

/// Persist a PKCE session (0600 on Unix) for a later `--code`
/// completion invocation.
pub(crate) fn save_pending_pkce_session(
    dir: &Path,
    sess: &primecortex_provider::oauth::PkceSession,
) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = oauth_pending_path(dir);
    let json = serde_json::to_string_pretty(sess)?;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    use std::io::Write as _;
    let mut file = opts.open(&path)?;
    file.write_all(json.as_bytes())?;
    Ok(())
}

/// Load the pending PKCE session, if any (`None` = no start yet).
pub(crate) fn load_pending_pkce_session(
    dir: &Path,
) -> anyhow::Result<Option<primecortex_provider::oauth::PkceSession>> {
    let path = oauth_pending_path(dir);
    if !path.exists() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(&path)?;
    let sess: primecortex_provider::oauth::PkceSession = serde_json::from_str(&text)
        .map_err(|e| anyhow::anyhow!("pending oauth session {} is corrupt: {e}", path.display()))?;
    Ok(Some(sess))
}

/// Remove the pending PKCE session file (best effort).
pub(crate) fn clear_pending_pkce_session(dir: &Path) {
    let _ = std::fs::remove_file(oauth_pending_path(dir));
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Extract the authorization `code` from `--code` input (CLI-36):
/// a bare code, or a full redirect URL carrying `code`/`state`/
/// `error` query params. A present `state` must match the pending
/// session's state when one is expected.
pub(crate) fn extract_oauth_code(
    input: &str,
    expected_state: Option<&str>,
) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("empty --code value".to_owned());
    }
    let query = trimmed.split_once('?').map(|(_, q)| q).unwrap_or("");
    if !query.is_empty() {
        let mut code: Option<String> = None;
        let mut state: Option<String> = None;
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                match k {
                    "code" => code = Some(percent_decode(v)),
                    "state" => state = Some(percent_decode(v)),
                    "error" => {
                        return Err(format!("provider returned error: {}", percent_decode(v)));
                    }
                    _ => {}
                }
            }
        }
        if let (Some(got), Some(expected)) = (&state, expected_state)
            && got != expected
        {
            return Err(
                "state mismatch (redirect does not belong to the pending session)".to_owned(),
            );
        }
        if let Some(code) = code.filter(|c| !c.is_empty()) {
            return Ok(code);
        }
        return Err("no `code` parameter in the redirect URL".to_owned());
    }
    // Bare code: first whitespace-separated token.
    Ok(trimmed.split_whitespace().next().unwrap_or("").to_owned())
}

/// Load the OAuth token store or exit 1 naming the corrupt file
/// (CLI-36: never a silent empty store reported as "not connected").
pub(crate) fn oauth_store_or_exit(dir: &Path) -> primecortex_provider::oauth::OAuthTokenStore {
    match primecortex_provider::oauth::OAuthTokenStore::load(dir) {
        Ok(store) => store,
        Err(e) => {
            eprintln!(
                "error: oauth token store {} could not be read: {e}                  (fix or remove the file; refusing to report an empty store)",
                primecortex_provider::oauth::OAuthTokenStore::path(dir).display()
            );
            std::process::exit(1);
        }
    }
}

pub(crate) async fn cmd_oauth(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("list");
    let rest = if args.is_empty() { args } else { &args[1..] };
    // `--code` is oauth-local (CLI-36 completion); peel it for the
    // strict shared parser.
    let code_input = match scan_local_token(rest, &["code"]) {
        Ok(code) => code,
        Err(message) => exit_usage(&format!(
            "usage: primecortex oauth start <provider> [--code CODE]
{message}"
        )),
    };
    let parser_args = peel_local_flags(rest, &["code"], &[]);
    let flags = parse_flags(&parser_args)?;
    let dir = data_dir(&flags);
    match sub {
        "list" | "status" => {
            let store = oauth_store_or_exit(&dir);
            for p in primecortex_provider::oauth::OAUTH_PROFILES {
                let status = if store.get(p.provider_id).is_some() {
                    "connected"
                } else {
                    "not connected"
                };
                println!("{:<14} {:<30} [{}]", p.provider_id, p.label, status);
            }
        }
        "start" | "login" => {
            let Some(pid) = flags.common.positional.first() else {
                exit_usage(
                    "usage: primecortex oauth start <provider> [--code CODE] (openai-codex|anthropic|google|kiro)",
                );
            };
            let Some(prof) = primecortex_provider::oauth::find_oauth_profile(pid) else {
                exit_usage(&format!("no OAuth profile for provider {pid}"));
            };
            if let Some(code_in) = code_input {
                // CLI-36 completion: exchange the pasted code against
                // the persisted pending PKCE session and store the token.
                let Some(sess) = load_pending_pkce_session(&dir)? else {
                    eprintln!(
                        "error: no pending OAuth session in {} — run `primecortex oauth start {}` first",
                        oauth_pending_path(&dir).display(),
                        prof.provider_id
                    );
                    std::process::exit(1);
                };
                if sess.provider_id != prof.provider_id {
                    eprintln!(
                        "error: pending OAuth session is for {} not {} — run `primecortex oauth start {}` first",
                        sess.provider_id, prof.provider_id, prof.provider_id
                    );
                    std::process::exit(1);
                }
                let code = match extract_oauth_code(&code_in, Some(&sess.state)) {
                    Ok(code) => code,
                    Err(message) => exit_usage(&format!("oauth start --code: {message}")),
                };
                let token =
                    primecortex_provider::oauth::exchange_pkce_code(prof, &sess, &code, None, None)
                        .await
                        .map_err(|e| anyhow::anyhow!("oauth token exchange failed: {e}"))?;
                let mut store = oauth_store_or_exit(&dir);
                store
                    .upsert(prof.provider_id, token, &dir)
                    .map_err(|e| anyhow::anyhow!("save oauth token: {e}"))?;
                clear_pending_pkce_session(&dir);
                println!("oauth: connected {} (token saved)", prof.provider_id);
                return Ok(());
            }
            let sess = primecortex_provider::oauth::start_pkce_session(prof, None, None)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            save_pending_pkce_session(&dir, &sess)?;
            println!("provider:      {}", prof.provider_id);
            println!("authorize_url: {}", sess.authorize_url);
            println!("redirect_uri:  {}", sess.redirect_uri);
            println!("note:          {}", prof.note);
            println!(
                "pending:       PKCE session saved at {} (0600)",
                oauth_pending_path(&dir).display()
            );
            println!(
                "complete:      after authorizing in your browser, run: \
                 primecortex oauth start {} --code <code-from-redirect>",
                prof.provider_id
            );
            println!("               (paste the bare code or the full redirect URL)");
        }
        "logout" => {
            let Some(pid) = flags.common.positional.first() else {
                exit_usage("usage: primecortex oauth logout <provider>");
            };
            let mut store = oauth_store_or_exit(&dir);
            let removed = store
                .remove(pid, &dir)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("oauth logout {pid}: removed={removed}");
        }
        other => exit_usage(&format!(
            "unknown oauth subcommand {other:?} (list|start|logout)"
        )),
    }
    Ok(())
}

#[cfg(test)]
mod oauth_flow_tests {
    use super::{
        clear_pending_pkce_session, extract_oauth_code, load_pending_pkce_session,
        save_pending_pkce_session,
    };
    use primecortex_provider::oauth::PkceSession;

    fn session() -> PkceSession {
        PkceSession {
            provider_id: "openai-codex".to_owned(),
            state: "state-123".to_owned(),
            code_verifier: "verifier-secret".to_owned(),
            code_challenge: "challenge".to_owned(),
            authorize_url: "https://example.invalid/authorize".to_owned(),
            redirect_uri: "http://127.0.0.1:1455/auth/callback".to_owned(),
        }
    }

    /// CLI-36: code extraction accepts bare codes and full redirect
    /// URLs, and rejects state mismatches / provider errors.
    #[test]
    fn extract_oauth_code_forms() {
        assert_eq!(
            extract_oauth_code("bare-code", Some("state-123")).expect("bare"),
            "bare-code"
        );
        assert_eq!(
            extract_oauth_code(
                "http://127.0.0.1:1455/auth/callback?code=abc%2Fdef&state=state-123",
                Some("state-123")
            )
            .expect("url"),
            "abc/def"
        );
        let mismatch =
            extract_oauth_code("http://127.0.0.1/cb?code=x&state=other", Some("state-123"))
                .expect_err("state mismatch");
        assert!(mismatch.contains("state mismatch"), "{mismatch}");
        let denied = extract_oauth_code("http://127.0.0.1/cb?error=access_denied", None)
            .expect_err("provider error");
        assert!(denied.contains("access_denied"), "{denied}");
        assert!(extract_oauth_code("  ", None).is_err());
    }

    /// CLI-36: the pending session round-trips through the data dir
    /// so a separate `--code` invocation can complete the exchange.
    #[test]
    fn pending_pkce_session_roundtrip() {
        let dir = std::env::temp_dir().join(format!("pc-cli36-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        assert!(load_pending_pkce_session(&dir).expect("absent").is_none());
        let sess = session();
        save_pending_pkce_session(&dir, &sess).expect("save");
        let loaded = load_pending_pkce_session(&dir)
            .expect("load")
            .expect("present");
        assert_eq!(loaded.provider_id, sess.provider_id);
        assert_eq!(loaded.state, sess.state);
        assert_eq!(loaded.code_verifier, sess.code_verifier);
        clear_pending_pkce_session(&dir);
        assert!(load_pending_pkce_session(&dir).expect("cleared").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
