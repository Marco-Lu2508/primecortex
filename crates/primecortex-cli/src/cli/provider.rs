//! Provider resolution from env/flags: live provider config, routing
//! config loading, per-role provider picking, and side-call providers.

use super::*;

// ---------------------------------------------------------------------------
// Config / provider resolution
// ---------------------------------------------------------------------------

pub(crate) fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// Live provider config from env (+ optional `--model` override).
pub(crate) struct LiveConfig {
    pub(crate) base_url: String,
    pub(crate) api_key: String,
    pub(crate) model: String,
    pub(crate) slug: String,
}

pub(crate) fn live_config(model_override: Option<&str>) -> Option<LiveConfig> {
    let key = env_nonempty("PRIMECORTEX_API_KEY")?;
    Some(LiveConfig {
        base_url: env_nonempty("PRIMECORTEX_BASE_URL")
            .unwrap_or_else(|| "https://openrouter.ai/api/v1".to_owned()),
        api_key: key,
        model: model_override
            .map(str::to_owned)
            .or_else(|| env_nonempty("PRIMECORTEX_MODEL"))
            .unwrap_or_else(|| "anthropic/claude-sonnet-4".to_owned()),
        slug: env_nonempty("PRIMECORTEX_PROVIDER").unwrap_or_else(|| "openrouter".to_owned()),
    })
}

pub(crate) fn live_provider(cfg: &LiveConfig) -> Arc<dyn Provider> {
    Arc::new(OpenAiCompatibleProvider::new(OpenAiCompatibleConfig {
        base_url: cfg.base_url.clone(),
        api_key: cfg.api_key.clone(),
        model: cfg.model.clone(),
        slug: cfg.slug.clone(),
        retry: RetryConfig::default(),
    }))
}

/// Default routing file name inside the data dir.
pub(crate) const ROUTING_FILE_NAME: &str = "routing.toml";

/// Where the routing config for this invocation comes from (for
/// doctor/error messages).
pub(crate) fn routing_source(flags: &Flags) -> Option<PathBuf> {
    flags
        .common
        .config
        .clone()
        .or_else(|| env_nonempty("PRIMECORTEX_CONFIG").map(PathBuf::from))
        .or_else(|| {
            let dir = data_dir(flags);
            let candidate = dir.join(ROUTING_FILE_NAME);
            candidate.is_file().then_some(candidate)
        })
}

/// Load the routing config for this invocation (`--config` >
/// `$PRIMECORTEX_CONFIG` > `<data-dir>/routing.toml` when present).
///
/// - No file anywhere → `Ok(None)` (env-only path, legacy behaviour).
/// - A named file that is missing/unreadable/unparseable, or whose
///   role resolution fails (unknown provider/wire) → loud `Err`
///   naming the file. Never a silent fake.
pub(crate) fn load_routing_config(flags: &Flags) -> anyhow::Result<Option<RoutingConfig>> {
    let named_explicit =
        flags.common.config.is_some() || env_nonempty("PRIMECORTEX_CONFIG").is_some();
    let Some(path) = routing_source(flags) else {
        return Ok(None);
    };
    let text = std::fs::read_to_string(&path).map_err(|e| {
        anyhow::anyhow!(
            "routing config {} could not be read: {e} (fix the path or remove --config/$PRIMECORTEX_CONFIG)",
            path.display()
        )
    })?;
    let mut cfg = RoutingConfig::from_toml(&text).map_err(|e| {
        anyhow::anyhow!(
            "routing config {} is invalid: {e} (check wires: chat_completions|responses|messages|bedrock|fake; providers/roles must match)",
            path.display()
        )
    })?;
    // Validate every role eagerly: an unknown provider/wire must fail
    // loudly here, not silently at first use. (Wire parsing is
    // serde-enum based: an unknown wire name already failed above.)
    for role in ModelRole::all() {
        cfg.resolve(role).map_err(|e| {
            anyhow::anyhow!(
                "routing config {} does not resolve role {}: {e}",
                path.display(),
                role.as_str()
            )
        })?;
    }
    let _ = named_explicit;
    apply_env_overrides(&mut cfg);
    // --model override layers onto the worker provider route model.
    if let Some(model) = &flags.common.model
        && let Ok(worker) = cfg.resolve(ModelRole::Worker)
        && let Some(route) = cfg.providers.get_mut(&worker.slug)
    {
        route.model = model.clone();
    }
    Ok(Some(cfg))
}

/// Whether `--fake` wins for this invocation (CLI-8): `--fake` forces
/// the deterministic fake unless a routing config was EXPLICITLY named
/// (`--config` / `$PRIMECORTEX_CONFIG`). A `<data-dir>/routing.toml`
/// that merely happens to exist never overrides an offline `--fake`
/// smoke check into live paid calls, and a broken data-dir routing
/// file never breaks `--fake`.
pub(crate) fn fake_wins(flags: &Flags) -> bool {
    flags.common.fake
        && flags.common.config.is_none()
        && env_nonempty("PRIMECORTEX_CONFIG").is_none()
}

/// Per-role `reasoning_effort` from the invocation's routing config
/// (CLI-9), when one loads and resolves (`None` on any failure — the
/// caller layers flag/env/default on top, so a broken config stays a
/// loud error on the provider path, not here).
pub(crate) fn route_reasoning_effort(
    flags: &Flags,
    role: primecortex_provider::routing::ModelRole,
) -> Option<String> {
    let cfg = load_routing_config(flags).ok().flatten()?;
    cfg.resolve(role).ok().and_then(|r| r.reasoning_effort)
}

/// Provider for one role — the single path all surfaces share
/// (run/repl/tui/acp/eval/schedule/wave/models).
///
/// Order: [`fake_wins`] (`--fake` with no explicitly named routing
/// config) returns the deterministic fake before any routing file is
/// read. With an explicitly named config (`--config`/
/// `$PRIMECORTEX_CONFIG`) the config decides (a `fake` wire stays
/// fake; any other wire is built by the registry and fails loudly
/// when unresolvable). Without any config: env-live
/// (`PRIMECORTEX_API_KEY`) or fake. A broken named config is an
/// `Err`, never a silent fallback.
pub(crate) fn pick_provider_for_role(
    flags: &Flags,
    role: ModelRole,
) -> anyhow::Result<Arc<dyn Provider>> {
    if fake_wins(flags) {
        return Ok(Arc::new(FakeProvider::text_only("ready")));
    }
    let routing = load_routing_config(flags)?;
    if let Some(cfg) = routing {
        let registry = ProviderRegistry::new(cfg);
        return registry.provider_for(role).map_err(|e| {
            anyhow::anyhow!(
                "routing config could not build provider for role {}: {e}",
                role.as_str()
            )
        });
    }
    if !flags.common.fake
        && let Some(cfg) = live_config(flags.common.model.as_deref())
    {
        return Ok(live_provider(&cfg));
    }
    if !flags.common.fake {
        let dir = data_dir(flags);
        if let Ok(pcfg) = ProvidersConfig::load(&dir)
            && let Some(r) = pcfg.resolve_active_any(flags.common.model.as_deref())
        {
            return Ok(primecortex_provider::catalog::build_provider_for_wire(
                &r.id,
                r.wire,
                r.api_key,
                r.base_url,
                r.model,
                r.region.as_deref(),
            ));
        }
    }
    Ok(Arc::new(FakeProvider::text_only("ready")))
}

pub(crate) fn provider_key_status_for(flags: &Flags) -> String {
    if flags.common.fake {
        return "offline".to_owned();
    }
    if env_nonempty("PRIMECORTEX_API_KEY").is_some() {
        return "env".to_owned();
    }
    let dir = data_dir(flags);
    if let Ok(pcfg) = ProvidersConfig::load(&dir)
        && let Some(r) = pcfg.resolve_active_any(flags.common.model.as_deref())
    {
        if r.is_custom {
            return if r.api_key.is_empty() {
                "custom".to_owned()
            } else {
                "saved".to_owned()
            };
        }
        if let Some(spec) = find_provider(&r.id) {
            return pcfg.status_label(spec).to_owned();
        }
    }
    "offline".to_owned()
}

/// Reviewer provider for reflection/distillation (honest fallback:
/// routing reviewer role → env-live → fake template provider).
///Never errors: reflection is learning, not control flow — a broken
/// routing config still surfaces a template reflection, labelled.
pub(crate) fn pick_provider_for_review(flags: &Flags) -> Arc<dyn Provider> {
    match pick_provider_for_role(flags, ModelRole::Reviewer) {
        Ok(provider) => provider,
        Err(_) => Arc::new(FakeProvider::text_only(
            "review the turn; repeat what worked.",
        )),
    }
}

/// Env-only variant kept for the TUI factory (no Flags in scope):
/// resolves through `PRIMECORTEX_CONFIG` only, loudly on error via
/// the returned Err (callers fall back to the factory provider only
/// for the *interactive* /model rebuild, never at startup).
pub(crate) fn routing_config_from_env() -> anyhow::Result<Option<RoutingConfig>> {
    let Some(path) = env_nonempty("PRIMECORTEX_CONFIG").map(PathBuf::from) else {
        return Ok(None);
    };
    let text = std::fs::read_to_string(&path)
        .map_err(|e| anyhow::anyhow!("routing config {} could not be read: {e}", path.display()))?;
    let mut cfg = RoutingConfig::from_toml(&text)
        .map_err(|e| anyhow::anyhow!("routing config {} is invalid: {e}", path.display()))?;
    apply_env_overrides(&mut cfg);
    Ok(Some(cfg))
}

/// Layer `PRIMECORTEX_MODEL`/`_BASE_URL`/`_PROVIDER`/`_REASONING` onto
/// the worker route of a parsed routing config.
pub(crate) fn apply_env_overrides(cfg: &mut RoutingConfig) {
    let worker = cfg
        .roles
        .entry("worker".to_owned())
        .or_insert_with(|| RoleRoute {
            provider: "openai-compatible".to_owned(),
            model: String::new(),
            fallbacks: Vec::new(),
            // Same default as AgentConfig (T7B: "high"), so a
            // config-seeded worker route and a direct agent agree.
            reasoning_effort: Some(primecortex_core::AgentConfig::default().reasoning_effort),
        });
    if let Some(model) = env_nonempty("PRIMECORTEX_MODEL") {
        worker.model = model;
    }
    if let Some(reasoning) = env_nonempty("PRIMECORTEX_REASONING") {
        worker.reasoning_effort = Some(reasoning);
    }
    // Base URL / slug live on the provider route, not the role route.
    let slug = worker.provider.clone();
    if let Some(route) = cfg.providers.get_mut(&slug) {
        if let Some(base) = env_nonempty("PRIMECORTEX_BASE_URL") {
            route.base_url = base;
        }
        if let Some(provider_slug) = env_nonempty("PRIMECORTEX_PROVIDER") {
            route.slug = provider_slug;
        }
    }
}

/// Build the compaction service for this invocation when a token
/// budget is configured (`--max-context-tokens` /
/// `$PRIMECORTEX_MAX_CONTEXT_TOKENS` / `$PRIMECORTEX_KEEP_RECENT`).
/// The Compactor resolves through the same registry as the worker
/// (fallback chain ends at the worker route). `None` = disabled.
pub(crate) fn build_compactor(flags: &Flags) -> Option<Arc<primecortex_core::Compactor>> {
    let budget = flags
        .agent
        .max_context_tokens
        .or_else(|| env_nonempty("PRIMECORTEX_MAX_CONTEXT_TOKENS").and_then(|v| v.parse().ok()))
        .unwrap_or(0);
    if budget == 0 {
        return None;
    }
    let keep_recent = flags
        .agent
        .keep_recent
        .or_else(|| env_nonempty("PRIMECORTEX_KEEP_RECENT").and_then(|v| v.parse().ok()))
        .unwrap_or(6);
    let cfg = match load_routing_config(flags) {
        Ok(Some(cfg)) if !fake_wins(flags) => cfg,
        Ok(Some(_)) => RoutingConfig::fake(),
        Ok(None) if flags.common.fake => RoutingConfig::fake(),
        Ok(None) => RoutingConfig::default(),
        Err(e) => {
            eprintln!("primecortex: routing config error (compaction disabled): {e}");
            return None;
        }
    };
    Some(Arc::new(primecortex_core::Compactor::new(
        Arc::new(ProviderRegistry::new(cfg)),
        primecortex_core::CompactionConfig::with_budget(budget, keep_recent),
    )))
}

/// Side-call provider (Masterplan 2.3): built only when
/// `PRIMECORTEX_SIDE_MODEL` is non-empty; empty/unset = `None` =
/// previous behaviour (Reviewer role for reflection/profile,
/// Compactor-role chain for compaction). This is a fixed routing
/// rule, not a learned router, and it introduces no new provider
/// wire — the model id is layered onto the existing resolution
/// paths:
/// - routing config present → the Reviewer route (existing wire,
///   base URL and key env) with its model overridden to the side id;
/// - else env-live → the live provider with the side model;
/// - fake/offline (no key or `--fake`) → the same deterministic
///   fake wire the reviewer pick falls back to (a model id has no
///   live meaning offline).
///
/// Never errors (like [`pick_provider_for_review`]): side-calls are
/// learning, not control flow, so a broken routing config degrades
/// to the live/fake fallback instead of failing the invocation.
pub(crate) fn pick_side_provider(flags: &Flags) -> Option<Arc<dyn Provider>> {
    let side_model = env_nonempty("PRIMECORTEX_SIDE_MODEL")?;
    if fake_wins(flags) {
        return Some(Arc::new(FakeProvider::text_only("ready")));
    }
    if let Ok(Some(mut cfg)) = load_routing_config(flags) {
        let provider_slug = cfg
            .roles
            .get("reviewer")
            .map(|r| r.provider.clone())
            .or_else(|| cfg.roles.get("worker").map(|r| r.provider.clone()))
            .unwrap_or_else(|| "openai-compatible".to_owned());
        cfg.roles
            .entry("reviewer".to_owned())
            .or_insert_with(|| RoleRoute {
                provider: provider_slug,
                model: String::new(),
                fallbacks: Vec::new(),
                reasoning_effort: None,
            })
            .model = side_model.clone();
        if let Ok(provider) = ProviderRegistry::new(cfg).provider_for(ModelRole::Reviewer) {
            return Some(provider);
        }
    }
    if !flags.common.fake
        && let Some(cfg) = live_config(Some(&side_model))
    {
        return Some(live_provider(&cfg));
    }
    Some(Arc::new(FakeProvider::text_only("ready")))
}

#[cfg(test)]
mod provider_tests {
    use super::apply_env_overrides;
    use primecortex_provider::routing::RoutingConfig;

    /// The worker route seeded by `apply_env_overrides` carries
    /// the AgentConfig effort default (`high`), not the old `max`
    /// seed — route-seeded and direct agents agree.
    #[test]
    fn seeded_worker_route_uses_the_agent_config_effort_default() {
        // Env-isolate the four vars the override reads (save/restore).
        let keys = [
            "PRIMECORTEX_MODEL",
            "PRIMECORTEX_REASONING",
            "PRIMECORTEX_BASE_URL",
            "PRIMECORTEX_PROVIDER",
        ];
        let saved: Vec<Option<String>> = keys.iter().map(|k| std::env::var(k).ok()).collect();
        for k in keys {
            unsafe { std::env::remove_var(k) };
        }
        let mut cfg = RoutingConfig::default();
        // Exercise the seeding branch (no worker route present).
        cfg.roles.clear();
        apply_env_overrides(&mut cfg);
        for (k, v) in keys.iter().zip(saved) {
            unsafe {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
        let worker = cfg.roles.get("worker").expect("seeded worker route");
        assert_eq!(
            worker.reasoning_effort.as_deref(),
            Some(
                primecortex_core::AgentConfig::default()
                    .reasoning_effort
                    .as_str()
            )
        );
        assert_eq!(worker.reasoning_effort.as_deref(), Some("high"));
    }

    /// CLI-8: `--fake` wins over a merely-present (even broken)
    /// `<data-dir>/routing.toml` — no live build, no routing error.
    #[test]
    fn fake_wins_over_broken_data_dir_routing() {
        let saved = std::env::var("PRIMECORTEX_CONFIG").ok();
        unsafe { std::env::remove_var("PRIMECORTEX_CONFIG") };
        let dir =
            std::env::temp_dir().join(format!("pc-cli8-fake-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("routing.toml"), "this is not [ valid toml").expect("broken");
        let flags = crate::cli::Flags {
            common: crate::cli::CommonFlags {
                fake: true,
                data_dir: Some(dir.clone()),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(super::fake_wins(&flags));
        let provider =
            super::pick_provider_for_role(&flags, primecortex_provider::routing::ModelRole::Worker)
                .expect("fake must win without loading the broken routing file");
        assert_eq!(provider.slug(), "fake");
        unsafe {
            match saved {
                Some(v) => std::env::set_var("PRIMECORTEX_CONFIG", v),
                None => std::env::remove_var("PRIMECORTEX_CONFIG"),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
