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

use primecortex_acp::AcpServer;
use primecortex_core::{Agent, AgentConfig};
use primecortex_eval::{Scenario, run_scenarios};
use primecortex_provider::Provider;
use primecortex_provider::fake::FakeProvider;
use primecortex_provider::openai_compatible::{OpenAiCompatibleConfig, OpenAiCompatibleProvider};
use primecortex_provider::retry::RetryConfig;
use primecortex_tools::{ToolContext, ToolRegistry, builtin_registry};
use primecortex_types::Message;
use std::sync::Arc;

fn registry() -> Arc<ToolRegistry> {
    Arc::new(builtin_registry())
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
            retry: RetryConfig::default(),
        },
    )))
}

fn fake_provider() -> Arc<dyn Provider> {
    Arc::new(FakeProvider::text_only("ready"))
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
    let args: Vec<String> = std::env::args().skip(1).collect();
    // ACP mode: stdout is the JSON-RPC wire, so logs MUST go to stderr.
    let acp_mode = matches!(
        args.first().map(String::as_str),
        Some("acp") | Some("serve")
    );
    let subscriber = tracing_subscriber::fmt().with_env_filter("primecortex=info");
    if acp_mode {
        // stdout is the JSON-RPC wire; tracing to stderr only.
        subscriber.with_writer(std::io::stderr).init();
    } else {
        subscriber.init();
    }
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
            // Real ACP agent: newline-delimited JSON-RPC over stdio
            // (Dirigent / agent-client-protocol v1). stdout is the
            // wire — nothing else may print there.
            eprintln!(
                "PrimeCortex ACP ready (provider={}, model={}); serving JSON-RPC on stdin/stdout",
                provider.slug(),
                provider.default_model()
            );
            let server = Arc::new(AcpServer::new(provider, tools, cfg, cwd));
            primecortex_acp::serve_stdio(server).await?;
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
