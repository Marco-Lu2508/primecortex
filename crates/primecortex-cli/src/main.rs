//! `primecortex` binary: REPL, ACP serve, eval and bench.
//!
//! Live default: Muse Ember 1.1 (`meta/muse-ember-1.1`) via an
//! OpenAI-compatible endpoint. Configure with env vars, never flags:
//!   PRIMECORTEX_BASE_URL (default https://openrouter.ai/api/v1)
//!   PRIMECORTEX_API_KEY  (required for live mode)
//!   PRIMECORTEX_MODEL    (default meta/muse-ember-1.1)
//!   PRIMECORTEX_PROVIDER (default openrouter; use lutzrouter with your router URL)
//!   PRIMECORTEX_REASONING (default max)
//! Without an API key the binary runs the deterministic fake provider so
//! `primecortex eval` and smoke tests work offline.

use primecortex_core::{Agent, AgentConfig};
use primecortex_eval::{Scenario, run_scenarios};
use primecortex_provider::Provider;
use primecortex_provider::fake::FakeProvider;
use primecortex_provider::openai_compatible::{OpenAiCompatibleConfig, OpenAiCompatibleProvider};
use primecortex_tools::builtins::ReadFileTool;
use primecortex_tools::{ToolContext, ToolRegistry};
use primecortex_types::Message;
use std::sync::Arc;

fn registry() -> Arc<ToolRegistry> {
    let mut r = ToolRegistry::new();
    r.register(Arc::new(ReadFileTool));
    Arc::new(r)
}

fn live_provider() -> Option<Arc<dyn Provider>> {
    let key = std::env::var("PRIMECORTEX_API_KEY")
        .ok()
        .filter(|k| !k.is_empty())?;
    let base = std::env::var("PRIMECORTEX_BASE_URL")
        .unwrap_or_else(|_| "https://openrouter.ai/api/v1".to_owned());
    let model =
        std::env::var("PRIMECORTEX_MODEL").unwrap_or_else(|_| "meta/muse-ember-1.1".to_owned());
    let slug = std::env::var("PRIMECORTEX_PROVIDER").unwrap_or_else(|_| "openrouter".to_owned());
    Some(Arc::new(OpenAiCompatibleProvider::new(
        OpenAiCompatibleConfig {
            base_url: base,
            api_key: key,
            model,
            slug,
            retry: primecortex_provider::retry::RetryConfig::default(),
        },
    )))
}

fn fake_provider() -> Arc<dyn Provider> {
    Arc::new(FakeProvider::text_only(
        "PrimeCortex fake provider: set PRIMECORTEX_API_KEY for live Muse Ember 1.1.",
    ))
}

fn agent_config() -> AgentConfig {
    let reasoning = std::env::var("PRIMECORTEX_REASONING").unwrap_or_else(|_| "max".to_owned());
    AgentConfig {
        reasoning_effort: reasoning,
        ..AgentConfig::default()
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter("primecortex=info")
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cwd = std::env::current_dir()?.to_string_lossy().into_owned();
    let provider: Arc<dyn Provider> = live_provider().map_or_else(fake_provider, |p| p);
    let tools = registry();
    let cfg = agent_config();

    match args.first().map(String::as_str) {
        Some("eval") | Some("bench") => {
            let scenarios = Scenario::builtin();
            let report = run_scenarios(Arc::clone(&provider), tools, cfg, cwd, &scenarios).await;
            for s in &report.scores {
                println!("{}: score={:.3} ({} ms)", s.name, s.score, s.millis);
            }
            println!("mean: {:.3}", report.mean);
            if report.mean < 0.5 {
                std::process::exit(1);
            }
        }
        Some("serve") | Some("acp") => {
            println!(
                "PrimeCortex ACP facade ready (provider={}, model={}). stdin/stdout transport lands with the Dirigent driver wave; use `primecortex repl` meanwhile.",
                provider.slug(),
                provider.default_model()
            );
        }
        Some("repl") | None => {
            println!(
                "PrimeCortex {} — provider={} model={} reasoning={}",
                env!("CARGO_PKG_VERSION"),
                provider.slug(),
                provider.default_model(),
                cfg.reasoning_effort
            );
            println!("Type a prompt and press Enter. Empty line or Ctrl-C exits.");
            let agent = Agent::new(provider, tools, cfg);
            let ctx = ToolContext {
                cwd,
                session_id: "cli-repl".to_owned(),
            };
            let mut history: Vec<Message> = Vec::new();
            let mut line = String::new();
            loop {
                line.clear();
                print!("> ");
                use std::io::Write;
                std::io::stdout().flush().ok();
                if std::io::stdin().read_line(&mut line)? == 0 {
                    break;
                }
                let text = line.trim();
                if text.is_empty() {
                    break;
                }
                match agent.run_turn(&mut history, text.to_owned(), &ctx).await {
                    Ok(out) => {
                        if !out.text.is_empty() {
                            println!("{}", out.text);
                        }
                        if !out.tools_run.is_empty() {
                            println!("[tools: {}]", out.tools_run.join(", "));
                        }
                    }
                    Err(e) => eprintln!("error: {e}"),
                }
            }
        }
        Some(other) => {
            eprintln!("unknown command: {other}\nusage: primecortex [repl|eval|bench|serve|acp]");
            std::process::exit(2);
        }
    }
    Ok(())
}
