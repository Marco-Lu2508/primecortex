//! OpenCode-compatible provider catalog & persisted credential store.
//!
//! Ships definitions for every major hosted, cloud, fast-inference, and local
//! provider so users can connect keys via `primecortex providers connect` or
//! directly inside the TUI (`/connect` / `Ctrl-P`) without memorizing URLs or
//! wire formats.
//!
//! Credentials live in `<data-dir>/providers.json` (mode `0600` on Unix) and
//! are never logged or returned unmasked in UI payloads.

use crate::Provider;
use crate::anthropic::{AnthropicConfig, AnthropicProvider};
use crate::bedrock::{BedrockConfig, BedrockProvider};
use crate::gemini::{GeminiConfig, GeminiProvider};
use crate::openai_compatible::{OpenAiCompatibleConfig, OpenAiCompatibleProvider};
use crate::probe::{probe_ollama, probe_openai_models};
use crate::responses::{ResponsesConfig, ResponsesProvider};
use crate::retry::RetryConfig;
pub use crate::routing::WireKind;
use primecortex_types::{PrimeCortexError, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// File name under `<data-dir>` holding saved provider keys & active choices.
pub const PROVIDERS_FILE_NAME: &str = "providers.json";

/// Broad grouping shown in the TUI provider picker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProviderCategory {
    /// Core flagship providers (Anthropic, OpenAI, Google, OpenRouter).
    Major,
    /// Enterprise cloud gateways (Bedrock, Vertex, Azure, Vercel).
    Cloud,
    /// Dedicated high-speed inference APIs (Groq, DeepSeek, xAI, Cerebras, ...).
    FastInference,
    /// Local/self-hosted servers (Ollama, LM Studio, llama.cpp, Custom).
    Local,
}

impl ProviderCategory {
    /// Short display label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Major => "Major",
            Self::Cloud => "Cloud",
            Self::FastInference => "Inference",
            Self::Local => "Local",
        }
    }
}

/// Static catalog entry for one provider.
#[derive(Debug, Clone)]
pub struct ProviderSpec {
    /// Stable slug (`anthropic`, `openai`, `openrouter`, ...).
    pub id: &'static str,
    /// Human-readable display name.
    pub name: &'static str,
    /// Transport wire spoken by this provider.
    pub wire: WireKind,
    /// Default base URL (empty for SigV4 Bedrock or user-supplied custom).
    pub base_url: &'static str,
    /// Primary environment variable name for the API key.
    pub env_var: &'static str,
    /// Secondary environment variable names accepted as aliases.
    pub alt_env_vars: &'static [&'static str],
    /// Recommended default model ID.
    pub default_model: &'static str,
    /// Curated model IDs available offline before a live `/models` refresh.
    pub models: &'static [&'static str],
    /// Whether this provider can run without an API key (e.g. Ollama).
    pub key_optional: bool,
    /// Category for UI grouping.
    pub category: ProviderCategory,
    /// Short one-line hint shown in `/connect`.
    pub note: &'static str,
}

/// Complete OpenCode-compatible provider catalog (28 providers).
pub const PROVIDER_CATALOG: &[ProviderSpec] = &[
    ProviderSpec {
        id: "anthropic",
        name: "Anthropic",
        wire: WireKind::Messages,
        base_url: "https://api.anthropic.com/v1",
        env_var: "ANTHROPIC_API_KEY",
        alt_env_vars: &[],
        default_model: "claude-sonnet-5-6",
        models: &[
            "claude-sonnet-5-6",
            "claude-opus-5-6",
            "claude-haiku-5-5",
            "claude-sonnet-5-5",
            "claude-opus-5-5",
        ],
        key_optional: false,
        category: ProviderCategory::Major,
        note: "Native Anthropic Messages API + prompt caching",
    },
    ProviderSpec {
        id: "openai",
        name: "OpenAI",
        wire: WireKind::Responses,
        base_url: "https://api.openai.com/v1",
        env_var: "OPENAI_API_KEY",
        alt_env_vars: &[],
        default_model: "gpt-6.3-astra",
        models: &[
            "gpt-6.3-astra",
            "gpt-6.2-sol",
            "gpt-6.2-astra",
            "gpt-6.1-terra",
            "gpt-6-luna",
        ],
        key_optional: false,
        category: ProviderCategory::Major,
        note: "Native OpenAI Responses API",
    },
    ProviderSpec {
        id: "openrouter",
        name: "OpenRouter",
        wire: WireKind::ChatCompletions,
        base_url: "https://openrouter.ai/api/v1",
        env_var: "OPENROUTER_API_KEY",
        alt_env_vars: &[],
        default_model: "anthropic/claude-sonnet-5.6",
        models: &[
            "anthropic/claude-sonnet-4",
            "anthropic/claude-opus-4",
            "openai/gpt-4.1",
            "google/gemini-2.5-pro",
            "deepseek/deepseek-r1",
            "qwen/qwen-2.5-coder-32b-instruct",
        ],
        key_optional: false,
        category: ProviderCategory::Major,
        note: "Unified gateway for 300+ models across providers",
    },
    ProviderSpec {
        id: "google",
        name: "Google Gemini",
        wire: WireKind::Gemini,
        base_url: "https://generativelanguage.googleapis.com/v1beta",
        env_var: "GEMINI_API_KEY",
        alt_env_vars: &["GOOGLE_GENERATIVE_AI_API_KEY", "PRIMECORTEX_GEMINI_API_KEY"],
        default_model: "gemini-helium",
        // Minimal offline fallback only — live model list comes from models.dev (24h auto-refresh),
        // Gemini live account discovery (`GET /models`), and free-form model ID input.
        models: &["gemini-2.5-flash"],
        key_optional: false,
        category: ProviderCategory::Major,
        note: "Google AI Studio / Gemini native SSE wire (dynamic models via models.dev + live discovery; thoughtSignature + thinkingLevel + cache usage)",
    },
    ProviderSpec {
        id: "xai",
        name: "xAI (Grok)",
        wire: WireKind::ChatCompletions,
        base_url: "https://api.x.ai/v1",
        env_var: "XAI_API_KEY",
        alt_env_vars: &[],
        default_model: "grok-4.7",
        models: &["grok-4.7", "grok-4.6", "grok-4.5", "grok-4.3"],
        key_optional: false,
        category: ProviderCategory::FastInference,
        note: "Grok models via xAI OpenAI-compatible API",
    },
    ProviderSpec {
        id: "deepseek",
        name: "DeepSeek",
        wire: WireKind::ChatCompletions,
        base_url: "https://api.deepseek.com/v1",
        env_var: "DEEPSEEK_API_KEY",
        alt_env_vars: &[],
        default_model: "deepseek-v4-flash",
        models: &["deepseek-v4-flash", "deepseek-v4-pro", "deepseek-flash"],
        key_optional: false,
        category: ProviderCategory::FastInference,
        note: "DeepSeek V3 / R1 reasoning API",
    },
    ProviderSpec {
        id: "groq",
        name: "Groq",
        wire: WireKind::ChatCompletions,
        base_url: "https://api.groq.com/openai/v1",
        env_var: "GROQ_API_KEY",
        alt_env_vars: &[],
        default_model: "llama-3.3-70b-versatile",
        models: &[
            "llama-3.3-70b-versatile",
            "qwen-qwq-32b",
            "deepseek-r1-distill-llama-70b",
            "meta-llama/llama-4-maverick-17b-128e-instruct",
        ],
        key_optional: false,
        category: ProviderCategory::FastInference,
        note: "Ultra-low-latency LPU inference",
    },
    ProviderSpec {
        id: "mistral",
        name: "Mistral AI",
        wire: WireKind::ChatCompletions,
        base_url: "https://api.mistral.ai/v1",
        env_var: "MISTRAL_API_KEY",
        alt_env_vars: &[],
        default_model: "mistral-large-latest",
        models: &[
            "mistral-large-latest",
            "codestral-latest",
            "mistral-medium-latest",
            "devstral-small-2505",
        ],
        key_optional: false,
        category: ProviderCategory::FastInference,
        note: "Mistral & Codestral endpoints",
    },
    ProviderSpec {
        id: "togetherai",
        name: "Together AI",
        wire: WireKind::ChatCompletions,
        base_url: "https://api.together.xyz/v1",
        env_var: "TOGETHER_API_KEY",
        alt_env_vars: &[],
        default_model: "Qwen/Qwen2.5-Coder-32B-Instruct",
        models: &[
            "Qwen/Qwen2.5-Coder-32B-Instruct",
            "deepseek-ai/DeepSeek-R1",
            "meta-llama/Llama-3.3-70B-Instruct-Turbo",
        ],
        key_optional: false,
        category: ProviderCategory::FastInference,
        note: "Open-weights inference cloud",
    },
    ProviderSpec {
        id: "fireworks-ai",
        name: "Fireworks AI",
        wire: WireKind::ChatCompletions,
        base_url: "https://api.fireworks.ai/inference/v1",
        env_var: "FIREWORKS_API_KEY",
        alt_env_vars: &[],
        default_model: "accounts/fireworks/models/deepseek-r1",
        models: &[
            "accounts/fireworks/models/deepseek-r1",
            "accounts/fireworks/models/qwen2p5-coder-32b-instruct",
        ],
        key_optional: false,
        category: ProviderCategory::FastInference,
        note: "High-throughput serverless inference",
    },
    ProviderSpec {
        id: "cerebras",
        name: "Cerebras",
        wire: WireKind::ChatCompletions,
        base_url: "https://api.cerebras.ai/v1",
        env_var: "CEREBRAS_API_KEY",
        alt_env_vars: &[],
        default_model: "qwen-3-32b",
        models: &["qwen-3-32b", "llama-3.3-70b"],
        key_optional: false,
        category: ProviderCategory::FastInference,
        note: "Wafer-scale high-speed inference",
    },
    ProviderSpec {
        id: "perplexity",
        name: "Perplexity",
        wire: WireKind::ChatCompletions,
        base_url: "https://api.perplexity.ai",
        env_var: "PERPLEXITY_API_KEY",
        alt_env_vars: &[],
        default_model: "sonar-pro",
        models: &["sonar-pro", "sonar", "sonar-reasoning-pro"],
        key_optional: false,
        category: ProviderCategory::FastInference,
        note: "Search-grounded Sonar models",
    },
    ProviderSpec {
        id: "cohere",
        name: "Cohere",
        wire: WireKind::ChatCompletions,
        base_url: "https://api.cohere.ai/compatibility/v1",
        env_var: "COHERE_API_KEY",
        alt_env_vars: &[],
        default_model: "command-a-03-2025",
        models: &["command-a-03-2025", "command-r-plus"],
        key_optional: false,
        category: ProviderCategory::FastInference,
        note: "Cohere OpenAI-compatible API",
    },
    ProviderSpec {
        id: "deepinfra",
        name: "DeepInfra",
        wire: WireKind::ChatCompletions,
        base_url: "https://api.deepinfra.com/v1/openai",
        env_var: "DEEPINFRA_API_KEY",
        alt_env_vars: &[],
        default_model: "Qwen/Qwen2.5-Coder-32B-Instruct",
        models: &["Qwen/Qwen2.5-Coder-32B-Instruct", "deepseek-ai/DeepSeek-V3"],
        key_optional: false,
        category: ProviderCategory::FastInference,
        note: "Serverless open-weights endpoints",
    },
    ProviderSpec {
        id: "huggingface",
        name: "Hugging Face",
        wire: WireKind::ChatCompletions,
        base_url: "https://router.huggingface.co/v1",
        env_var: "HUGGINGFACE_API_KEY",
        alt_env_vars: &["HF_TOKEN"],
        default_model: "Qwen/Qwen2.5-Coder-32B-Instruct",
        models: &[
            "Qwen/Qwen2.5-Coder-32B-Instruct",
            "meta-llama/Llama-3.3-70B-Instruct",
        ],
        key_optional: false,
        category: ProviderCategory::FastInference,
        note: "Hugging Face Inference Router",
    },
    ProviderSpec {
        id: "moonshot",
        name: "Moonshot AI (Kimi)",
        wire: WireKind::ChatCompletions,
        base_url: "https://api.moonshot.ai/v1",
        env_var: "MOONSHOT_API_KEY",
        alt_env_vars: &[],
        default_model: "kimi-k2-0711-preview",
        models: &["kimi-k2-0711-preview", "moonshot-v1-128k"],
        key_optional: false,
        category: ProviderCategory::FastInference,
        note: "Moonshot / Kimi API",
    },
    ProviderSpec {
        id: "alibaba",
        name: "Alibaba DashScope (Qwen)",
        wire: WireKind::ChatCompletions,
        base_url: "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
        env_var: "DASHSCOPE_API_KEY",
        alt_env_vars: &["ALIBABA_API_KEY"],
        default_model: "qwen-plus",
        models: &["qwen-plus", "qwen-max", "qwen3-coder-plus"],
        key_optional: false,
        category: ProviderCategory::FastInference,
        note: "Qwen / DashScope OpenAI-compatible endpoint",
    },
    ProviderSpec {
        id: "venice",
        name: "Venice AI",
        wire: WireKind::ChatCompletions,
        base_url: "https://api.venice.ai/api/v1",
        env_var: "VENICE_API_KEY",
        alt_env_vars: &[],
        default_model: "llama-3.3-70b",
        models: &["llama-3.3-70b", "deepseek-r1-671b"],
        key_optional: false,
        category: ProviderCategory::FastInference,
        note: "Privacy-focused Venice inference",
    },
    ProviderSpec {
        id: "baseten",
        name: "Baseten",
        wire: WireKind::ChatCompletions,
        base_url: "https://inference.baseten.co/v1",
        env_var: "BASETEN_API_KEY",
        alt_env_vars: &[],
        default_model: "deepseek-ai/DeepSeek-V3",
        models: &["deepseek-ai/DeepSeek-V3"],
        key_optional: false,
        category: ProviderCategory::FastInference,
        note: "Baseten Model APIs",
    },
    ProviderSpec {
        id: "nvidia",
        name: "NVIDIA NIM",
        wire: WireKind::ChatCompletions,
        base_url: "https://integrate.api.nvidia.com/v1",
        env_var: "NVIDIA_API_KEY",
        alt_env_vars: &[],
        default_model: "meta/llama-3.3-70b-instruct",
        models: &[
            "meta/llama-3.3-70b-instruct",
            "qwen/qwen2.5-coder-32b-instruct",
        ],
        key_optional: false,
        category: ProviderCategory::FastInference,
        note: "NVIDIA build.nvidia.com NIM endpoints",
    },
    ProviderSpec {
        id: "vercel",
        name: "Vercel AI Gateway",
        wire: WireKind::ChatCompletions,
        base_url: "https://ai-gateway.vercel.sh/v1",
        env_var: "VERCEL_AI_API_KEY",
        alt_env_vars: &["AI_GATEWAY_API_KEY"],
        default_model: "anthropic/claude-sonnet-5.6",
        models: &["anthropic/claude-sonnet-4", "openai/gpt-4.1"],
        key_optional: false,
        category: ProviderCategory::Cloud,
        note: "Unified Vercel AI Gateway",
    },
    ProviderSpec {
        id: "amazon-bedrock",
        name: "Amazon Bedrock",
        wire: WireKind::Bedrock,
        base_url: "",
        env_var: "AWS_ACCESS_KEY_ID",
        alt_env_vars: &[],
        default_model: "anthropic.claude-sonnet-4-20250514-v1:0",
        models: &[
            "anthropic.claude-sonnet-4-20250514-v1:0",
            "anthropic.claude-3-7-sonnet-20250219-v1:0",
            "eu.anthropic.claude-sonnet-4-20250514-v1:0",
        ],
        key_optional: false,
        category: ProviderCategory::Cloud,
        note: "Native SigV4 Converse stream (AWS_ACCESS_KEY_ID/SECRET/REGION)",
    },
    ProviderSpec {
        id: "azure",
        name: "Azure AI Foundry",
        wire: WireKind::AzureFoundry,
        base_url: "https://YOUR_RESOURCE.services.ai.azure.com",
        env_var: "AZURE_AI_FOUNDRY_API_KEY",
        alt_env_vars: &["AZURE_OPENAI_API_KEY", "AZURE_FOUNDRY_ENTRA_TOKEN"],
        default_model: "gpt-4o",
        // Minimal offline fallback only — active deployments & models are resolved dynamically via
        // models.dev (24h auto-refresh), live Azure deployment discovery, and free-form deployment names.
        models: &["gpt-4o"],
        key_optional: false,
        category: ProviderCategory::Cloud,
        note: "All 4 Azure AI Foundry wires (OpenAI Chat & Responses, Anthropic Claude, MaaS) with dynamic models.dev + live deployment discovery",
    },
    ProviderSpec {
        id: "google-vertex",
        name: "Google Vertex AI",
        wire: WireKind::Vertex,
        base_url: "",
        env_var: "GOOGLE_APPLICATION_CREDENTIALS",
        alt_env_vars: &["GOOGLE_VERTEX_API_KEY", "GOOGLE_CLOUD_PROJECT"],
        default_model: "gemini-helium",
        // Minimal offline fallback only — all chat, partner & MaaS models are resolved dynamically
        // from models.dev (24h auto-refresh), Vertex live discovery, and free-form model IDs.
        models: &["gemini-2.5-flash"],
        key_optional: true,
        category: ProviderCategory::Cloud,
        note: "All 5 Vertex wires (Gemini, OpenAI/MaaS Partner, Anthropic Claude, Mistral rawPredict, Meta Muse Responses) with dynamic models.dev + live discovery",
    },
    ProviderSpec {
        id: "ollama",
        name: "Ollama (Local)",
        wire: WireKind::ChatCompletions,
        base_url: "http://127.0.0.1:11434/v1",
        env_var: "OLLAMA_API_KEY",
        alt_env_vars: &[],
        default_model: "qwen2.5-coder:14b",
        models: &["qwen2.5-coder:14b", "llama3.3", "deepseek-r1:14b"],
        key_optional: true,
        category: ProviderCategory::Local,
        note: "Local Ollama server (no API key required)",
    },
    ProviderSpec {
        id: "lmstudio",
        name: "LM Studio (Local)",
        wire: WireKind::ChatCompletions,
        base_url: "http://127.0.0.1:1234/v1",
        env_var: "LMSTUDIO_API_KEY",
        alt_env_vars: &[],
        default_model: "local-model",
        models: &["local-model"],
        key_optional: true,
        category: ProviderCategory::Local,
        note: "Local LM Studio server on port 1234",
    },
    ProviderSpec {
        id: "openai-codex",
        name: "OpenAI Codex / ChatGPT (OAuth)",
        wire: WireKind::Responses,
        base_url: "https://api.openai.com/v1",
        env_var: "OPENAI_API_KEY",
        alt_env_vars: &[],
        default_model: "gpt-6.3-astra",
        models: &["gpt-5.5", "gpt-5.6-terra", "o3", "o4-mini", "gpt-4.1"],
        key_optional: true,
        category: ProviderCategory::Major,
        note: "ChatGPT Plus / Pro / Team via OAuth PKCE (CLI: primecortex oauth start openai-codex)",
    },
    ProviderSpec {
        id: "kiro",
        name: "AWS Kiro (OAuth)",
        wire: WireKind::ChatCompletions,
        base_url: "https://codewhisperer.us-east-1.amazonaws.com/v1",
        env_var: "KIRO_ACCESS_TOKEN",
        alt_env_vars: &["KIRO_API_KEY"],
        default_model: "claude-sonnet-5-6",
        models: &["claude-sonnet-4-6", "claude-opus-4-7", "claude-haiku-4-5"],
        key_optional: true,
        category: ProviderCategory::Cloud,
        note: "AWS Kiro / Builder ID subscription OAuth or custom Kiro shim endpoint",
    },
    ProviderSpec {
        id: "opencode",
        name: "OpenCode Zen",
        wire: WireKind::ChatCompletions,
        base_url: "https://opencode.ai/inference/openai/v1",
        env_var: "OPENCODE_API_KEY",
        alt_env_vars: &[],
        default_model: "claude-sonnet-5-6",
        models: &[
            "claude-sonnet-4-6",
            "gpt-5.5",
            "gemini-2.5-pro",
            "deepseek-v4-pro",
        ],
        key_optional: false,
        category: ProviderCategory::Major,
        note: "OpenCode unified inference gateway (150+ models)",
    },
    ProviderSpec {
        id: "kilo",
        name: "Kilo Gateway",
        wire: WireKind::ChatCompletions,
        base_url: "https://api.kilo.ai/api/gateway",
        env_var: "KILO_API_KEY",
        alt_env_vars: &[],
        default_model: "anthropic/claude-sonnet-4.6",
        models: &["anthropic/claude-sonnet-4.6", "openai/gpt-6.3-astra"],
        key_optional: false,
        category: ProviderCategory::Cloud,
        note: "Kilo multi-provider router (450+ models)",
    },
    ProviderSpec {
        id: "nano-gpt",
        name: "NanoGPT",
        wire: WireKind::ChatCompletions,
        base_url: "https://nano-gpt.com/api/v1",
        env_var: "NANOGPT_API_KEY",
        alt_env_vars: &[],
        default_model: "claude-sonnet-5-6",
        models: &["claude-sonnet-4-6", "gpt-5.5", "deepseek-r1"],
        key_optional: false,
        category: ProviderCategory::Cloud,
        note: "Pay-per-prompt gateway with 600+ models",
    },
    ProviderSpec {
        id: "cloudflare-ai-gateway",
        name: "Cloudflare AI Gateway",
        wire: WireKind::ChatCompletions,
        base_url: "https://gateway.ai.cloudflare.com/v1/ACCOUNT_ID/GATEWAY_ID/compat",
        env_var: "CLOUDFLARE_API_TOKEN",
        alt_env_vars: &["CF_AIG_TOKEN"],
        default_model: "anthropic/claude-sonnet-5.6",
        models: &["anthropic/claude-sonnet-5.6", "openai/gpt-6.3-astra"],
        key_optional: false,
        category: ProviderCategory::Cloud,
        note: "Cloudflare AI Gateway unified /compat endpoint",
    },
    ProviderSpec {
        id: "zhipuai",
        name: "Z.AI / Zhipu GLM",
        wire: WireKind::ChatCompletions,
        base_url: "https://api.z.ai/api/paas/v4",
        env_var: "ZHIPU_API_KEY",
        alt_env_vars: &["ZAI_API_KEY"],
        default_model: "glm-5.1",
        models: &["glm-5.1", "glm-5", "glm-4.5-air"],
        key_optional: false,
        category: ProviderCategory::FastInference,
        note: "Zhipu / Z.AI GLM coding & reasoning models",
    },
    ProviderSpec {
        id: "minimax",
        name: "MiniMax",
        wire: WireKind::ChatCompletions,
        base_url: "https://api.minimax.io/v1",
        env_var: "MINIMAX_API_KEY",
        alt_env_vars: &[],
        default_model: "MiniMax-M3",
        models: &["MiniMax-M3", "MiniMax-M2.7", "MiniMax-M2.5"],
        key_optional: false,
        category: ProviderCategory::FastInference,
        note: "MiniMax M3 / M2.7 long-context coding models",
    },
    ProviderSpec {
        id: "sambanova",
        name: "SambaNova Cloud",
        wire: WireKind::ChatCompletions,
        base_url: "https://api.sambanova.ai/v1",
        env_var: "SAMBANOVA_API_KEY",
        alt_env_vars: &[],
        default_model: "DeepSeek-R1",
        models: &["DeepSeek-R1", "Meta-Llama-3.3-70B-Instruct"],
        key_optional: false,
        category: ProviderCategory::FastInference,
        note: "Ultra-fast RDU inference",
    },
    ProviderSpec {
        id: "nebius",
        name: "Nebius AI Studio",
        wire: WireKind::ChatCompletions,
        base_url: "https://api.studio.nebius.ai/v1",
        env_var: "NEBIUS_API_KEY",
        alt_env_vars: &[],
        default_model: "deepseek-ai/DeepSeek-R1",
        models: &["deepseek-ai/DeepSeek-R1", "Qwen/Qwen2.5-Coder-32B-Instruct"],
        key_optional: false,
        category: ProviderCategory::FastInference,
        note: "European GPU cloud inference",
    },
    ProviderSpec {
        id: "novita-ai",
        name: "Novita AI",
        wire: WireKind::ChatCompletions,
        base_url: "https://api.novita.ai/v3/openai",
        env_var: "NOVITA_API_KEY",
        alt_env_vars: &[],
        default_model: "deepseek/deepseek-r1",
        models: &["deepseek/deepseek-r1", "deepseek/deepseek-v3"],
        key_optional: false,
        category: ProviderCategory::FastInference,
        note: "Novita AI OpenAI-compatible inference",
    },
    ProviderSpec {
        id: "hyperbolic",
        name: "Hyperbolic",
        wire: WireKind::ChatCompletions,
        base_url: "https://api.hyperbolic.xyz/v1",
        env_var: "HYPERBOLIC_API_KEY",
        alt_env_vars: &[],
        default_model: "deepseek-ai/DeepSeek-R1",
        models: &["deepseek-ai/DeepSeek-R1", "Qwen/Qwen2.5-Coder-32B-Instruct"],
        key_optional: false,
        category: ProviderCategory::FastInference,
        note: "Hyperbolic serverless open-weights inference",
    },
    ProviderSpec {
        id: "siliconflow",
        name: "SiliconFlow",
        wire: WireKind::ChatCompletions,
        base_url: "https://api.siliconflow.com/v1",
        env_var: "SILICONFLOW_API_KEY",
        alt_env_vars: &[],
        default_model: "deepseek-ai/DeepSeek-R1",
        models: &["deepseek-ai/DeepSeek-R1", "Qwen/Qwen3-235B-A22B"],
        key_optional: false,
        category: ProviderCategory::FastInference,
        note: "SiliconFlow open-weights API",
    },
    ProviderSpec {
        id: "scaleway",
        name: "Scaleway Generative APIs",
        wire: WireKind::ChatCompletions,
        base_url: "https://api.scaleway.ai/v1",
        env_var: "SCALEWAY_API_KEY",
        alt_env_vars: &["SCW_SECRET_KEY"],
        default_model: "deepseek-r1-distill-llama-70b",
        models: &[
            "deepseek-r1-distill-llama-70b",
            "qwen2.5-coder-32b-instruct",
        ],
        key_optional: false,
        category: ProviderCategory::Cloud,
        note: "EU-sovereign Scaleway inference (France)",
    },
    ProviderSpec {
        id: "helicone",
        name: "Helicone AI Gateway",
        wire: WireKind::ChatCompletions,
        base_url: "https://ai-gateway.helicone.ai/v1",
        env_var: "HELICONE_API_KEY",
        alt_env_vars: &[],
        default_model: "anthropic/claude-sonnet-5.6",
        models: &["anthropic/claude-sonnet-5.6", "openai/gpt-6.3-astra"],
        key_optional: false,
        category: ProviderCategory::Cloud,
        note: "Helicone observability & routing gateway",
    },
    ProviderSpec {
        id: "requesty",
        name: "Requesty",
        wire: WireKind::ChatCompletions,
        base_url: "https://router.requesty.ai/v1",
        env_var: "REQUESTY_API_KEY",
        alt_env_vars: &[],
        default_model: "anthropic/claude-sonnet-5.6",
        models: &["anthropic/claude-sonnet-5.6", "openai/gpt-6.3-astra"],
        key_optional: false,
        category: ProviderCategory::Cloud,
        note: "Requesty router (200+ models)",
    },
    ProviderSpec {
        id: "poe",
        name: "Poe",
        wire: WireKind::ChatCompletions,
        base_url: "https://api.poe.com/v1",
        env_var: "POE_API_KEY",
        alt_env_vars: &[],
        default_model: "Claude-Sonnet-4.6",
        models: &["Claude-Sonnet-4.6", "GPT-5.5", "Gemini-2.5-Pro"],
        key_optional: false,
        category: ProviderCategory::Cloud,
        note: "Poe unified API",
    },
    ProviderSpec {
        id: "databricks",
        name: "Databricks Model Serving",
        wire: WireKind::ChatCompletions,
        base_url: "https://YOUR_WORKSPACE.cloud.databricks.com/serving-endpoints",
        env_var: "DATABRICKS_TOKEN",
        alt_env_vars: &[],
        default_model: "databricks-claude-sonnet-4",
        models: &[
            "databricks-claude-sonnet-4",
            "databricks-meta-llama-3-3-70b-instruct",
        ],
        key_optional: false,
        category: ProviderCategory::Cloud,
        note: "Set workspace endpoint URL + DATABRICKS_TOKEN",
    },
    ProviderSpec {
        id: "prime",
        name: "Prime Inference",
        wire: WireKind::ChatCompletions,
        base_url: "https://api.pinference.ai/api/v1",
        env_var: "PRIME_API_KEY",
        alt_env_vars: &[],
        default_model: "deepseek/deepseek-r1",
        models: &["deepseek/deepseek-r1", "qwen/qwen3-coder"],
        key_optional: false,
        category: ProviderCategory::FastInference,
        note: "Prime Intellect inference gateway",
    },
    ProviderSpec {
        id: "vllm",
        name: "vLLM (Local / Self-Hosted)",
        wire: WireKind::ChatCompletions,
        base_url: "http://127.0.0.1:8000/v1",
        env_var: "VLLM_API_KEY",
        alt_env_vars: &[],
        default_model: "default",
        models: &["default"],
        key_optional: true,
        category: ProviderCategory::Local,
        note: "Self-hosted vLLM OpenAI-compatible server",
    },
    ProviderSpec {
        id: "llamacpp",
        name: "llama.cpp / fLLM (Local)",
        wire: WireKind::ChatCompletions,
        base_url: "http://127.0.0.1:8080/v1",
        env_var: "LLAMACPP_API_KEY",
        alt_env_vars: &[],
        default_model: "local-model",
        models: &["local-model"],
        key_optional: true,
        category: ProviderCategory::Local,
        note: "Local llama-server or fLLM inference endpoint",
    },
    ProviderSpec {
        id: "custom",
        name: "Custom OpenAI-Compatible",
        wire: WireKind::ChatCompletions,
        base_url: "http://127.0.0.1:8000/v1",
        env_var: "PRIMECORTEX_API_KEY",
        alt_env_vars: &[],
        default_model: "default",
        models: &["default"],
        key_optional: true,
        category: ProviderCategory::Local,
        note: "Any /v1/chat/completions, /v1/responses or /v1/messages gateway",
    },
];

/// Curated region / endpoint preset shown in CLI, TUI and Web provider setup
/// (especially for AWS Bedrock, Google Vertex AI, Azure OpenAI, Cloudflare AI Gateway).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EndpointPreset {
    /// Short display label (e.g. `EU Frankfurt (eu-central-1)`).
    pub label: String,
    /// Optional region slug (Bedrock / Vertex).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// Endpoint base URL (may contain placeholders for Azure/Cloudflare).
    pub base_url: String,
    /// Optional recommended model prefix (`eu.`, `us.`, `apac.` for Bedrock).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_prefix: Option<String>,
}

/// Curated endpoint/region presets for cloud providers that require selecting a region or resource.
#[must_use]
pub fn endpoint_presets_for(provider_id: &str) -> Vec<EndpointPreset> {
    match provider_id.trim().to_ascii_lowercase().as_str() {
        "amazon-bedrock" | "bedrock" | "aws" => vec![
            EndpointPreset {
                label: "EU Frankfurt (eu-central-1)".into(),
                region: Some("eu-central-1".into()),
                base_url: "https://bedrock-runtime.eu-central-1.amazonaws.com".into(),
                model_prefix: Some("eu.".into()),
            },
            EndpointPreset {
                label: "EU Ireland (eu-west-1)".into(),
                region: Some("eu-west-1".into()),
                base_url: "https://bedrock-runtime.eu-west-1.amazonaws.com".into(),
                model_prefix: Some("eu.".into()),
            },
            EndpointPreset {
                label: "US Virginia (us-east-1)".into(),
                region: Some("us-east-1".into()),
                base_url: "https://bedrock-runtime.us-east-1.amazonaws.com".into(),
                model_prefix: Some("us.".into()),
            },
            EndpointPreset {
                label: "US Oregon (us-west-2)".into(),
                region: Some("us-west-2".into()),
                base_url: "https://bedrock-runtime.us-west-2.amazonaws.com".into(),
                model_prefix: Some("us.".into()),
            },
            EndpointPreset {
                label: "AP Tokyo (ap-northeast-1)".into(),
                region: Some("ap-northeast-1".into()),
                base_url: "https://bedrock-runtime.ap-northeast-1.amazonaws.com".into(),
                model_prefix: Some("apac.".into()),
            },
        ],
        "google-vertex" | "vertex" => vec![
            EndpointPreset {
                label: "Global Vertex Endpoint".into(),
                region: Some("global".into()),
                base_url: "https://aiplatform.googleapis.com/v1beta1".into(),
                model_prefix: None,
            },
            EndpointPreset {
                label: "EU Multi-Region (eu)".into(),
                region: Some("eu".into()),
                base_url: "https://aiplatform.eu.rep.googleapis.com/v1beta1".into(),
                model_prefix: None,
            },
            EndpointPreset {
                label: "US Multi-Region (us)".into(),
                region: Some("us".into()),
                base_url: "https://aiplatform.us.rep.googleapis.com/v1beta1".into(),
                model_prefix: None,
            },
            EndpointPreset {
                label: "US Central (us-central1)".into(),
                region: Some("us-central1".into()),
                base_url: "https://us-central1-aiplatform.googleapis.com/v1beta1".into(),
                model_prefix: None,
            },
            EndpointPreset {
                label: "EU Netherlands (europe-west4)".into(),
                region: Some("europe-west4".into()),
                base_url: "https://europe-west4-aiplatform.googleapis.com/v1beta1".into(),
                model_prefix: None,
            },
            EndpointPreset {
                label: "EU Belgium (europe-west1)".into(),
                region: Some("europe-west1".into()),
                base_url: "https://europe-west1-aiplatform.googleapis.com/v1beta1".into(),
                model_prefix: None,
            },
            EndpointPreset {
                label: "Asia Tokyo (asia-northeast1)".into(),
                region: Some("asia-northeast1".into()),
                base_url: "https://asia-northeast1-aiplatform.googleapis.com/v1beta1".into(),
                model_prefix: None,
            },
        ],
        "azure" | "azure-openai" => vec![
            EndpointPreset {
                label: "Azure OpenAI v1 (/openai/v1)".into(),
                region: None,
                base_url: "https://YOUR_RESOURCE.openai.azure.com/openai/v1".into(),
                model_prefix: None,
            },
            EndpointPreset {
                label: "Azure AI Foundry (services.ai.azure.com)".into(),
                region: None,
                base_url: "https://YOUR_PROJECT.services.ai.azure.com/models".into(),
                model_prefix: None,
            },
        ],
        "cloudflare-ai-gateway" => vec![EndpointPreset {
            label: "Cloudflare AI Gateway /compat".into(),
            region: None,
            base_url: "https://gateway.ai.cloudflare.com/v1/ACCOUNT_ID/GATEWAY_ID/compat".into(),
            model_prefix: None,
        }],
        _ => Vec::new(),
    }
}

/// Look up a catalog provider by id (case-insensitive, supports common aliases).
#[must_use]
pub fn find_provider(id: &str) -> Option<&'static ProviderSpec> {
    let needle = id.trim().to_ascii_lowercase();
    let normalized = match needle.as_str() {
        "gemini" => "google",
        "bedrock" | "aws" => "amazon-bedrock",
        "vertex" => "google-vertex",
        "together" => "togetherai",
        "fireworks" => "fireworks-ai",
        "codex" | "chatgpt" => "openai-codex",
        "glm" | "zai" | "zhipu" => "zhipuai",
        "novita" => "novita-ai",
        "cloudflare" => "cloudflare-ai-gateway",
        "litellm" => "custom",
        other => other,
    };
    PROVIDER_CATALOG.iter().find(|p| p.id == normalized)
}

/// Mask an API key for safe display (`sk-or-••••1234`).
#[must_use]
pub fn mask_key(key: &str) -> String {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 8 {
        return "••••••••".to_owned();
    }
    let head: String = chars.iter().take(4).collect();
    let tail: String = chars.iter().skip(chars.len() - 4).collect();
    format!("{head}••••{tail}")
}

/// One saved provider entry inside `<data-dir>/providers.json`.
#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedProviderEntry {
    /// Stored API key (optional for local/env-based providers).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub api_key: String,
    /// Optional overridden base URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Preferred default model for this provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    /// Optional AWS region (Amazon Bedrock) or GCP location (Vertex AI).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// Optional cloud deployment / project identifier (Azure deployment, GCP project).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment: Option<String>,
    /// Optional auth mode (`api_key`, `oauth`, `sigv4`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_mode: Option<String>,
    /// Whether the user explicitly enabled/connected this provider.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Optional explicit allowlist of model IDs for this provider ("Meine Modelle").
    /// When set and non-empty, the chat picker shows only these IDs (enriched with
    /// metadata from `models.dev`) instead of dumping the entire catalog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_models: Option<Vec<String>>,
    /// When true (or when live-discovered models exist), hide unconfigured `models.dev`
    /// catalog entries and use `models.dev` strictly for metadata enrichment.
    #[serde(default)]
    pub only_discovered: bool,
}

const fn default_true() -> bool {
    true
}

impl std::fmt::Debug for SavedProviderEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SavedProviderEntry")
            .field("api_key", &crate::redacted_debug(&self.api_key))
            .field("base_url", &self.base_url)
            .field("default_model", &self.default_model)
            .field("region", &self.region)
            .field("deployment", &self.deployment)
            .field("auth_mode", &self.auth_mode)
            .field("enabled", &self.enabled)
            .field("allowed_models", &self.allowed_models)
            .field("only_discovered", &self.only_discovered)
            .finish()
    }
}

/// Returns true if a model ID is clearly a non-chat specialized model (embeddings,
/// pure TTS/transcription, pure image/video generation, moderation, reranking)
/// that should be hidden from the chat model picker by default.
#[must_use]
pub fn is_non_chat_model(id: &str) -> bool {
    let s = id.trim().to_ascii_lowercase();
    if s.is_empty() {
        return false;
    }
    let tail = s.rsplit('/').next().unwrap_or(&s);
    tail.contains("embedding")
        || tail.starts_with("embed-")
        || tail.contains("-embed-")
        || tail.ends_with("-embed")
        || tail.starts_with("text-embedding")
        || tail.starts_with("bge-")
        || tail.starts_with("e5-")
        || tail.starts_with("voyage-")
        || tail.starts_with("rerank")
        || tail.contains("-rerank")
        || tail.starts_with("tts-")
        || tail.ends_with("-tts")
        || tail.contains("-tts-")
        || tail.starts_with("whisper")
        || tail.contains("-transcribe")
        || tail.starts_with("grok-imagine")
        || tail.starts_with("dall-e")
        || tail.starts_with("gpt-image")
        || tail.starts_with("imagen")
        || tail.contains("nano-banana")
        || tail.contains("-image-")
        || tail.ends_with("-image")
        || tail.contains("image-preview")
        || tail.starts_with("ideogram")
        || tail.starts_with("recraft")
        || tail.starts_with("veo-")
        || tail.starts_with("veo@")
        || tail.starts_with("sora-")
        || tail.starts_with("kling")
        || tail.starts_with("flux-")
        || tail.starts_with("stable-diffusion")
        || tail.starts_with("sdxl")
        || tail.contains("audio-preview")
        || tail.contains("moderation")
        || tail.starts_with("chirp")
        || tail.starts_with("lyria")
}

/// One user-defined custom provider saved inside `<data-dir>/providers.json`.
#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CustomProviderSpec {
    /// Stable slug (`my-vllm`, `local-proxy`, ...).
    pub id: String,
    /// Display name shown in TUI/Web.
    pub name: String,
    /// Wire protocol spoken (`chat_completions`, `responses`, `messages`, `gemini`).
    #[serde(default)]
    pub wire: WireKind,
    /// Endpoint base URL (e.g. `http://127.0.0.1:8000/v1`).
    pub base_url: String,
    /// Optional API key.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub api_key: String,
    /// Default model ID.
    pub default_model: String,
    /// Enabled flag.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Optional explicit allowlist of model IDs for this custom provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_models: Option<Vec<String>>,
    /// When true, restrict picker strictly to `allowed_models` / discovered models.
    #[serde(default)]
    pub only_discovered: bool,
}

/// Resolved provider configuration ready to instantiate a [`Provider`].
#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedProvider {
    pub id: String,
    pub name: String,
    pub wire: WireKind,
    pub api_key: String,
    pub base_url: String,
    pub model: String,
    pub region: Option<String>,
    pub is_custom: bool,
}

impl std::fmt::Debug for CustomProviderSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CustomProviderSpec")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("wire", &self.wire)
            .field("base_url", &self.base_url)
            .field("api_key", &crate::redacted_debug(&self.api_key))
            .field("default_model", &self.default_model)
            .field("enabled", &self.enabled)
            .field("allowed_models", &self.allowed_models)
            .field("only_discovered", &self.only_discovered)
            .finish()
    }
}

impl std::fmt::Debug for ResolvedProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedProvider")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("wire", &self.wire)
            .field("api_key", &crate::redacted_debug(&self.api_key))
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("region", &self.region)
            .field("is_custom", &self.is_custom)
            .finish()
    }
}

/// Persisted credential & UI preference document (`<data-dir>/providers.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProvidersConfig {
    /// Currently selected active provider slug (e.g. `openrouter`, `anthropic`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_provider: Option<String>,
    /// Currently selected active model ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_model: Option<String>,
    /// Active TUI/Web theme slug (`copper-graphite`, `paper-light`, `tokyo-night`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    /// Preferred reasoning effort (`off`, `low`, `medium`, `high`, `xhigh`, `max`).
    /// Clamped per model against [`crate::models_dev::ReasoningSupport`] at turn time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// Saved provider credentials/overrides keyed by catalog ID.
    #[serde(default)]
    pub providers: BTreeMap<String, SavedProviderEntry>,
    /// User-defined custom endpoints keyed by custom slug.
    #[serde(default)]
    pub custom_providers: BTreeMap<String, CustomProviderSpec>,
}

impl ProvidersConfig {
    /// Path to `providers.json` inside `data_dir`.
    #[must_use]
    pub fn file_path(data_dir: &Path) -> PathBuf {
        data_dir.join(PROVIDERS_FILE_NAME)
    }

    /// Load from `<data-dir>/providers.json`, returning `Default` if absent.
    pub fn load(data_dir: &Path) -> Result<Self> {
        let path = Self::file_path(data_dir);
        if !path.is_file() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(&path)
            .map_err(|e| PrimeCortexError::Storage(format!("read {}: {e}", path.display())))?;
        serde_json::from_str(&raw)
            .map_err(|e| PrimeCortexError::InvalidInput(format!("parse {}: {e}", path.display())))
    }

    /// Atomically save `<data-dir>/providers.json` with restrictive `0600` permissions on Unix.
    pub fn save(&self, data_dir: &Path) -> Result<PathBuf> {
        std::fs::create_dir_all(data_dir)
            .map_err(|e| PrimeCortexError::Storage(format!("mkdir {}: {e}", data_dir.display())))?;
        let path = Self::file_path(data_dir);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let tmp = data_dir.join(format!(
            ".{PROVIDERS_FILE_NAME}.tmp.{}.{nanos}",
            std::process::id()
        ));
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| PrimeCortexError::Storage(format!("serialize providers.json: {e}")))?;
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)
                .map_err(|e| PrimeCortexError::Storage(format!("open {}: {e}", tmp.display())))?;
            f.write_all(json.as_bytes())
                .map_err(|e| PrimeCortexError::Storage(format!("write {}: {e}", tmp.display())))?;
            f.sync_all()
                .map_err(|e| PrimeCortexError::Storage(format!("sync {}: {e}", tmp.display())))?;
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&tmp, json)
                .map_err(|e| PrimeCortexError::Storage(format!("write {}: {e}", tmp.display())))?;
        }
        std::fs::rename(&tmp, &path)
            .map_err(|e| PrimeCortexError::Storage(format!("rename {}: {e}", path.display())))?;
        Ok(path)
    }

    /// Upsert credentials for one provider and optionally set it active.
    pub fn connect_provider(
        &mut self,
        id: &str,
        api_key: String,
        base_url: Option<String>,
        default_model: Option<String>,
        activate: bool,
    ) -> Result<&'static ProviderSpec> {
        let spec = find_provider(id)
            .ok_or_else(|| PrimeCortexError::InvalidInput(format!("unknown provider: {id}")))?;
        let entry = self.providers.entry(spec.id.to_owned()).or_default();
        if !api_key.trim().is_empty() {
            entry.api_key = api_key.trim().to_owned();
        }
        if let Some(url) = base_url.filter(|u| !u.trim().is_empty()) {
            entry.base_url = Some(url.trim().to_owned());
        }
        if let Some(model) = default_model.as_ref().filter(|m| !m.trim().is_empty()) {
            entry.default_model = Some(model.trim().to_owned());
        }
        entry.enabled = true;
        if activate {
            self.active_provider = Some(spec.id.to_owned());
            let chosen_model = default_model
                .filter(|m| !m.trim().is_empty())
                .or_else(|| entry.default_model.clone())
                .unwrap_or_else(|| spec.default_model.to_owned());
            self.active_model = Some(chosen_model);
        }
        Ok(spec)
    }

    /// Save or update a named custom provider and optionally set it active.
    pub fn save_custom_provider(
        &mut self,
        mut custom: CustomProviderSpec,
        activate: bool,
    ) -> Result<()> {
        let slug = custom.id.trim().to_ascii_lowercase();
        if slug.is_empty()
            || !slug
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(PrimeCortexError::InvalidInput(format!(
                "invalid custom provider slug `{}` (use a-z, 0-9, -, _)",
                custom.id
            )));
        }
        if custom.base_url.trim().is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "custom provider requires a non-empty base_url".into(),
            ));
        }
        if custom.default_model.trim().is_empty() {
            custom.default_model = "default".to_owned();
        }
        if custom.name.trim().is_empty() {
            custom.name = slug.clone();
        }
        custom.id = slug.clone();
        custom.base_url = custom.base_url.trim().to_owned();
        custom.api_key = custom.api_key.trim().to_owned();
        custom.default_model = custom.default_model.trim().to_owned();
        custom.enabled = true;
        if activate {
            self.active_provider = Some(slug.clone());
            self.active_model = Some(custom.default_model.clone());
        }
        self.custom_providers.insert(slug, custom);
        Ok(())
    }

    /// Remove stored credentials for a built-in or custom provider.
    pub fn remove_provider(&mut self, id: &str) -> bool {
        let canonical = find_provider(id).map_or(id, |s| s.id);
        let removed_builtin = self.providers.remove(canonical).is_some();
        let removed_custom = self
            .custom_providers
            .remove(&id.trim().to_ascii_lowercase())
            .is_some();
        if self.active_provider.as_deref() == Some(canonical)
            || self.active_provider.as_deref() == Some(id.trim())
        {
            self.active_provider = None;
            self.active_model = None;
        }
        removed_builtin || removed_custom
    }

    /// Effective API key for `spec` (saved entry wins over env vars).
    /// Supports `${ENV_VAR}` and `${ENV_VAR:-default}` templating so shared configs
    /// never need plaintext secrets.
    #[must_use]
    pub fn effective_key(&self, spec: &ProviderSpec) -> Option<String> {
        if let Some(saved) = self.providers.get(spec.id)
            && !saved.api_key.trim().is_empty()
        {
            let expanded = crate::env_template::expand_env_templates_lossy(&saved.api_key);
            if !expanded.trim().is_empty() {
                return Some(expanded);
            }
        }
        env_var_nonempty(spec.env_var)
            .or_else(|| spec.alt_env_vars.iter().find_map(|v| env_var_nonempty(v)))
    }

    /// Effective base URL for `spec` (expands `${ENV_VAR}` templates if present).
    #[must_use]
    pub fn effective_base_url(&self, spec: &ProviderSpec) -> String {
        let raw = self
            .providers
            .get(spec.id)
            .and_then(|s| s.base_url.as_ref())
            .filter(|u| !u.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| spec.base_url.to_owned());
        crate::env_template::expand_env_templates_lossy(&raw)
    }

    /// Effective default model for `spec`.
    #[must_use]
    pub fn effective_model(&self, spec: &ProviderSpec) -> String {
        if self.active_provider.as_deref() == Some(spec.id)
            && let Some(m) = self.active_model.as_ref().filter(|m| !m.trim().is_empty())
        {
            return m.clone();
        }
        self.providers
            .get(spec.id)
            .and_then(|s| s.default_model.as_ref())
            .filter(|m| !m.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| spec.default_model.to_owned())
    }

    /// True when this provider has credentials configured (or needs none and is enabled).
    #[must_use]
    pub fn is_configured(&self, spec: &ProviderSpec) -> bool {
        if self.effective_key(spec).is_some() {
            return true;
        }
        spec.key_optional && self.providers.get(spec.id).is_some_and(|e| e.enabled)
    }

    /// Source badge (`store` / `env` / `local` / `unset`) for TUI/CLI tables.
    #[must_use]
    pub fn status_label(&self, spec: &ProviderSpec) -> &'static str {
        if let Some(saved) = self.providers.get(spec.id) {
            if !saved.api_key.trim().is_empty() {
                return "saved";
            }
            if spec.key_optional && saved.enabled {
                return "local";
            }
        }
        if env_var_nonempty(spec.env_var).is_some()
            || spec
                .alt_env_vars
                .iter()
                .any(|v| env_var_nonempty(v).is_some())
        {
            return "env";
        }
        if spec.key_optional {
            return "local-opt";
        }
        "unset"
    }

    /// Resolve the active `(ProviderSpec, api_key, base_url, model)` when a
    /// provider has been explicitly connected/selected in `providers.json`.
    /// Never silently triggers live calls solely from ambient host env vars
    /// (users see `[env]` in `/connect` and activate with one click or `providers use`).
    #[must_use]
    pub fn resolve_active(
        &self,
        model_override: Option<&str>,
    ) -> Option<(&'static ProviderSpec, String, String, String)> {
        if let Some(id) = self.active_provider.as_deref() {
            // An unknown id (removed or custom provider) is no reason to
            // send the prompt to a different one either.
            let spec = find_provider(id)?;
            let key = self.effective_key(spec).unwrap_or_default();
            if !key.is_empty() || spec.key_optional {
                let base_url = self.effective_base_url(spec);
                let model = model_override
                    .map(str::trim)
                    .filter(|m| !m.is_empty())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| self.effective_model(spec));
                return Some((spec, key, base_url, model));
            }
            // PROV-16: an explicit selection whose key is gone
            // resolves to NOTHING — never silently reroute prompts
            // (and any secrets in context) to another provider.
            return None;
        }
        // No selection made: fall back to any saved provider with a
        // stored key (documented convenience; there is no selection
        // to override).
        for (id, saved) in &self.providers {
            if saved.enabled
                && !saved.api_key.trim().is_empty()
                && let Some(spec) = find_provider(id)
            {
                let base_url = self.effective_base_url(spec);
                let model = model_override
                    .map(str::trim)
                    .filter(|m| !m.is_empty())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| self.effective_model(spec));
                return Some((
                    spec,
                    crate::env_template::expand_env_templates_lossy(&saved.api_key),
                    base_url,
                    model,
                ));
            }
        }
        None
    }

    /// Resolve active provider across both built-in catalog entries and user custom providers.
    #[must_use]
    pub fn resolve_active_any(&self, model_override: Option<&str>) -> Option<ResolvedProvider> {
        if let Some(id) = self.active_provider.as_deref() {
            if let Some(custom) = self.custom_providers.get(id)
                && custom.enabled
            {
                let model = model_override
                    .map(str::trim)
                    .filter(|m| !m.is_empty())
                    .map(ToOwned::to_owned)
                    .or_else(|| self.active_model.clone())
                    .unwrap_or_else(|| custom.default_model.clone());
                return Some(ResolvedProvider {
                    id: custom.id.clone(),
                    name: custom.name.clone(),
                    wire: custom.wire,
                    api_key: crate::env_template::expand_env_templates_lossy(&custom.api_key),
                    base_url: crate::env_template::expand_env_templates_lossy(&custom.base_url),
                    model,
                    region: None,
                    is_custom: true,
                });
            }
            if let Some(spec) = find_provider(id) {
                let key = self.effective_key(spec).unwrap_or_default();
                if !key.is_empty() || spec.key_optional {
                    let base_url = self.effective_base_url(spec);
                    let model = model_override
                        .map(str::trim)
                        .filter(|m| !m.is_empty())
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| self.effective_model(spec));
                    let region = self.providers.get(spec.id).and_then(|s| s.region.clone());
                    return Some(ResolvedProvider {
                        id: spec.id.to_owned(),
                        name: spec.name.to_owned(),
                        wire: spec.wire,
                        api_key: key,
                        base_url,
                        model,
                        region,
                        is_custom: false,
                    });
                }
            }
            // PROV-16: selection is authoritative — an unusable
            // selected provider (missing key, disabled custom,
            // unknown id) resolves to None, never to another
            // saved/custom provider.
            return None;
        }
        // No selection made: documented fallbacks below (any saved
        // provider via resolve_active, else first enabled custom).
        if let Some((spec, key, base_url, model)) = self.resolve_active(model_override) {
            let region = self.providers.get(spec.id).and_then(|s| s.region.clone());
            return Some(ResolvedProvider {
                id: spec.id.to_owned(),
                name: spec.name.to_owned(),
                wire: spec.wire,
                api_key: key,
                base_url,
                model,
                region,
                is_custom: false,
            });
        }
        for custom in self.custom_providers.values() {
            if custom.enabled {
                let model = model_override
                    .map(str::trim)
                    .filter(|m| !m.is_empty())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| custom.default_model.clone());
                return Some(ResolvedProvider {
                    id: custom.id.clone(),
                    name: custom.name.clone(),
                    wire: custom.wire,
                    api_key: custom.api_key.clone(),
                    base_url: custom.base_url.clone(),
                    model,
                    region: None,
                    is_custom: true,
                });
            }
        }
        None
    }

    /// Resolve and instantiate any configured provider (built-in or custom) for `id`.
    #[must_use]
    pub fn build_provider_for(
        &self,
        id: &str,
        model_override: Option<&str>,
    ) -> Option<Arc<dyn Provider>> {
        if let Some(custom) = self.custom_providers.get(id) {
            let model = model_override
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| custom.default_model.clone());
            return Some(build_provider_for_wire(
                &custom.id,
                custom.wire,
                custom.api_key.clone(),
                custom.base_url.clone(),
                model,
                None,
            ));
        }
        let spec = find_provider(id)?;
        let key = self
            .effective_key(spec)
            .or_else(|| spec.key_optional.then(String::new))?;
        let base = self.effective_base_url(spec);
        let model = model_override
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| self.effective_model(spec));
        let region = self
            .providers
            .get(spec.id)
            .and_then(|s| s.region.as_deref());
        Some(build_catalog_provider(spec, key, base, model, region))
    }

    /// Fetch models for any built-in or custom provider ID (free `GET /models` or static list).
    pub async fn fetch_models_for(&self, id: &str) -> Result<Vec<String>> {
        if let Some(custom) = self.custom_providers.get(id) {
            return match custom.wire {
                WireKind::ChatCompletions | WireKind::Responses => {
                    probe_openai_models(&custom.base_url, &custom.api_key).await
                }
                _ => Ok(vec![custom.default_model.clone()]),
            };
        }
        let spec = find_provider(id)
            .ok_or_else(|| PrimeCortexError::NotFound(format!("unknown provider `{id}`")))?;
        let key = self.effective_key(spec).unwrap_or_default();
        let base = self.effective_base_url(spec);
        fetch_catalog_models(spec, &key, &base).await
    }
}

/// Build a concrete [`Provider`] directly from wire + credentials.
#[must_use]
pub fn build_provider_for_wire(
    slug: &str,
    wire: WireKind,
    api_key: String,
    base_url: String,
    model: String,
    region: Option<&str>,
) -> Arc<dyn Provider> {
    match wire {
        WireKind::Messages => Arc::new(AnthropicProvider::new(AnthropicConfig {
            base_url,
            api_key,
            model,
            slug: slug.to_owned(),
            retry: RetryConfig::default(),
        })),
        WireKind::Responses => Arc::new(ResponsesProvider::new(ResponsesConfig {
            base_url,
            api_key,
            model,
            slug: slug.to_owned(),
            retry: RetryConfig::default(),
        })),
        WireKind::Gemini => Arc::new(GeminiProvider::new(GeminiConfig {
            base_url,
            api_key,
            model,
            slug: slug.to_owned(),
            retry: RetryConfig::default(),
        })),
        WireKind::Bedrock => {
            let mut bcfg = BedrockConfig::from_env(model);
            // D18: a stored key passed to the builder is USED as
            // the access key id instead of being ignored.
            if !api_key.trim().is_empty() {
                bcfg.access_key_id = api_key.trim().to_owned();
            }
            bcfg.slug = slug.to_owned();
            if let Some(r) = region.filter(|r| !r.trim().is_empty()) {
                bcfg.region = r.to_owned();
            }
            if !base_url.trim().is_empty() {
                bcfg.base_url = Some(base_url);
            }
            Arc::new(BedrockProvider::new(bcfg))
        }
        WireKind::Vertex => {
            let wire_v = crate::vertex::VertexWire::infer_for_model(&model);
            let trimmed_key = api_key.trim();
            let (auth, sa_project) = if !trimmed_key.is_empty() {
                // PROV-17: malformed SA JSON / credential files
                // become Broken (loud error at first use) — the raw
                // credential string is never sent as a bearer token.
                crate::vertex::VertexAuth::from_stored_key(trimmed_key)
            } else if trimmed_key.is_empty()
                && std::env::var("GOOGLE_APPLICATION_CREDENTIALS")
                    .is_ok_and(|v| !v.trim().is_empty())
            {
                // ADC is used ONLY when explicitly configured via
                // GOOGLE_APPLICATION_CREDENTIALS (item 10) — ambient
                // ~/.config/gcloud files never activate silently
                // (D18). With no key and no explicit ADC env, the
                // empty bearer fails loudly at first use.
                crate::vertex::VertexAuth::from_adc().unwrap_or_else(|_| {
                    (crate::vertex::VertexAuth::StaticBearer(String::new()), None)
                })
            } else if trimmed_key.is_empty() {
                (crate::vertex::VertexAuth::StaticBearer(String::new()), None)
            } else {
                (
                    crate::vertex::VertexAuth::StaticBearer(trimmed_key.to_owned()),
                    None,
                )
            };
            let project_id = sa_project
                .or_else(|| env_var_nonempty("GOOGLE_CLOUD_PROJECT"))
                .or_else(|| env_var_nonempty("VERTEX_PROJECT_ID"))
                .unwrap_or_default();
            let location = region
                .map(str::trim)
                .filter(|r| !r.is_empty())
                .map(ToOwned::to_owned)
                .or_else(|| env_var_nonempty("GOOGLE_CLOUD_LOCATION"))
                .or_else(|| env_var_nonempty("VERTEX_LOCATION"))
                .unwrap_or_else(|| "global".to_owned());
            let endpoint_override =
                if base_url.trim().is_empty() || base_url.contains("aiplatform.googleapis.com") {
                    None
                } else {
                    Some(base_url)
                };
            let api_version = env_var_nonempty("VERTEX_API_VERSION")
                .unwrap_or_else(|| crate::vertex::DEFAULT_VERTEX_API_VERSION.to_owned());
            Arc::new(crate::vertex::VertexProvider::new(
                crate::vertex::VertexConfig {
                    project_id,
                    location,
                    model,
                    wire: wire_v,
                    auth,
                    api_version,
                    endpoint_override,
                    labels: std::collections::BTreeMap::new(),
                    retry: RetryConfig::default(),
                },
            ))
        }
        WireKind::AzureFoundry => {
            let wire_az = crate::azure_foundry::AzureFoundryWire::infer_for_model(&model);
            let api_version = env_var_nonempty("AZURE_OPENAI_API_VERSION").unwrap_or_default();
            Arc::new(crate::azure_foundry::AzureFoundryProvider::new(
                crate::azure_foundry::AzureFoundryConfig {
                    endpoint: base_url,
                    deployment: model,
                    api_version,
                    auth: crate::azure_foundry::AzureAuth::from_secret(api_key),
                    wire: wire_az,
                    retry: RetryConfig::default(),
                },
            ))
        }
        WireKind::ChatCompletions => {
            Arc::new(OpenAiCompatibleProvider::new(OpenAiCompatibleConfig {
                base_url,
                api_key,
                model,
                slug: slug.to_owned(),
                retry: RetryConfig::default(),
            }))
        }
        // D19: the Fake wire is the offline deterministic fake,
        // never a real HTTP client pointed at a bogus base URL.
        WireKind::Fake => Arc::new(crate::fake::FakeProvider::text_only("ready")),
    }
}

fn env_var_nonempty(name: &str) -> Option<String> {
    if name.trim().is_empty() {
        return None;
    }
    crate::env_nonempty(name)
}

/// Build a concrete [`Provider`] from a catalog entry + credentials.
#[must_use]
pub fn build_catalog_provider(
    spec: &ProviderSpec,
    api_key: String,
    base_url: String,
    model: String,
    region: Option<&str>,
) -> Arc<dyn Provider> {
    let base = if base_url.trim().is_empty() {
        spec.base_url.to_owned()
    } else {
        base_url
    };
    let mdl = if model.trim().is_empty() {
        spec.default_model.to_owned()
    } else {
        model
    };
    build_provider_for_wire(spec.id, spec.wire, api_key, base, mdl, region)
}

/// Fetch live model IDs from a provider when supported (`GET /models` or Ollama `/api/tags`).
/// Never runs paid completion requests.
pub async fn fetch_catalog_models(
    spec: &ProviderSpec,
    api_key: &str,
    base_url: &str,
) -> Result<Vec<String>> {
    let base = if base_url.trim().is_empty() {
        spec.base_url
    } else {
        base_url.trim()
    };
    if spec.id == "ollama" {
        let trimmed = base.trim_end_matches('/');
        let ollama_base = trimmed.strip_suffix("/v1").unwrap_or(trimmed);
        let infos = probe_ollama(ollama_base).await?;
        return Ok(infos.into_iter().map(|m| m.name).collect());
    }
    match spec.wire {
        WireKind::ChatCompletions | WireKind::Responses => probe_openai_models(base, api_key).await,
        WireKind::Messages
        | WireKind::Gemini
        | WireKind::Bedrock
        | WireKind::Vertex
        | WireKind::AzureFoundry
        | WireKind::Fake => Ok(spec.models.iter().map(|m| (*m).to_owned()).collect()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn catalog_ids_are_unique_and_non_empty() {
        assert!(PROVIDER_CATALOG.len() >= 25);
        let mut seen = HashSet::new();
        for spec in PROVIDER_CATALOG {
            assert!(!spec.id.is_empty());
            assert!(!spec.name.is_empty());
            assert!(!spec.default_model.is_empty());
            assert!(seen.insert(spec.id), "duplicate provider id: {}", spec.id);
        }
        assert!(find_provider("anthropic").is_some());
        assert!(find_provider("gemini").is_some_and(|p| p.id == "google"));
        assert!(find_provider("bedrock").is_some_and(|p| p.id == "amazon-bedrock"));
        assert!(find_provider("ollama").is_some_and(|p| p.key_optional));
    }

    #[test]
    fn a_git_token_never_counts_as_a_model_provider() {
        assert!(find_provider("github-models").is_none());
        assert!(find_provider("github").is_none());
        for spec in PROVIDER_CATALOG {
            for var in std::iter::once(&spec.env_var).chain(spec.alt_env_vars) {
                assert!(!["GITHUB_TOKEN", "GH_TOKEN"].contains(var), "{}", spec.id);
            }
        }
    }

    #[test]
    fn mask_key_hides_secret_middle() {
        assert_eq!(mask_key(""), "");
        assert_eq!(mask_key("short"), "••••••••");
        assert_eq!(mask_key("sk-or-v1-1234567890abcd"), "sk-o••••abcd");
    }

    #[test]
    fn credentials_store_roundtrip_and_unix_permissions() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("pc-prov-{}-{nanos}", std::process::id()));
        let mut cfg = ProvidersConfig::default();
        cfg.connect_provider(
            "openrouter",
            "sk-or-test-key-9999".to_owned(),
            None,
            Some("anthropic/claude-sonnet-4".to_owned()),
            true,
        )
        .expect("connect");
        cfg.theme = Some("tokyo-night".to_owned());
        let saved_path = cfg.save(&dir).expect("save");
        assert!(saved_path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&saved_path)
                .expect("meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        let loaded = ProvidersConfig::load(&dir).expect("load");
        assert_eq!(loaded, cfg);
        let (spec, key, base, model) = loaded.resolve_active(None).expect("resolve");
        assert_eq!(spec.id, "openrouter");
        assert_eq!(key, "sk-or-test-key-9999");
        assert_eq!(base, "https://openrouter.ai/api/v1");
        assert_eq!(model, "anthropic/claude-sonnet-4");

        assert!(loaded.clone().remove_provider("openrouter"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn custom_provider_roundtrip_and_resolve_any() {
        let mut cfg = ProvidersConfig::default();
        cfg.save_custom_provider(
            CustomProviderSpec {
                id: "my-vllm".to_owned(),
                name: "Local vLLM".to_owned(),
                wire: WireKind::ChatCompletions,
                base_url: "http://127.0.0.1:8000/v1".to_owned(),
                api_key: String::new(),
                default_model: "qwen3-coder".to_owned(),
                enabled: true,
                allowed_models: Some(vec!["qwen3-coder".to_owned(), "qwen3-32b".to_owned()]),
                only_discovered: true,
            },
            true,
        )
        .expect("save custom");
        let resolved = cfg.resolve_active_any(None).expect("resolve custom");
        assert!(resolved.is_custom);
        assert_eq!(resolved.id, "my-vllm");
        assert_eq!(resolved.base_url, "http://127.0.0.1:8000/v1");
        assert_eq!(resolved.model, "qwen3-coder");
        assert!(cfg.build_provider_for("my-vllm", None).is_some());
        assert!(cfg.remove_provider("my-vllm"));
        assert!(cfg.resolve_active_any(None).is_none());

        assert!(is_non_chat_model("text-embedding-3-large"));
        assert!(is_non_chat_model("openai/text-embedding-ada-002"));
        assert!(is_non_chat_model("tts-1-hd"));
        assert!(is_non_chat_model("whisper-1"));
        assert!(is_non_chat_model("imagen-3.0-generate-002"));
        assert!(is_non_chat_model("dall-e-3"));
        assert!(!is_non_chat_model("gpt-5.2"));
        assert!(!is_non_chat_model("gemini-2.5-pro"));
        assert!(!is_non_chat_model("meta/muse-ember-1.1"));
        assert!(!is_non_chat_model("My-CaseSensitive-Deployment"));
    }

    #[test]
    fn saved_and_resolved_debug_redact_api_keys() {
        // D13 regression for catalog credential types.
        let secret = "catalog-secret-key-60606";
        let entry = SavedProviderEntry {
            api_key: secret.to_owned(),
            ..SavedProviderEntry::default()
        };
        assert!(!format!("{entry:?}").contains(secret));
        let custom = CustomProviderSpec {
            api_key: secret.to_owned(),
            ..CustomProviderSpec::default()
        };
        assert!(!format!("{custom:?}").contains(secret));
        let resolved = ResolvedProvider {
            id: "x".into(),
            name: "x".into(),
            wire: WireKind::ChatCompletions,
            api_key: secret.to_owned(),
            base_url: String::new(),
            model: "m".into(),
            region: None,
            is_custom: false,
        };
        assert!(!format!("{resolved:?}").contains(secret));
    }

    #[test]
    fn selected_provider_without_key_never_reroutes_to_another() {
        // PROV-16 regression: active selection is authoritative.
        // (baseten: obscure env var, unset in test environments;
        // its saved entry carries no key.)
        let mut cfg = ProvidersConfig {
            active_provider: Some("baseten".to_owned()),
            ..Default::default()
        };
        cfg.providers.insert(
            "baseten".to_owned(),
            SavedProviderEntry {
                api_key: String::new(),
                enabled: true,
                ..SavedProviderEntry::default()
            },
        );
        cfg.providers.insert(
            "openai".to_owned(),
            SavedProviderEntry {
                api_key: "sk-test-other-provider".to_owned(),
                enabled: true,
                ..SavedProviderEntry::default()
            },
        );
        assert!(cfg.resolve_active(None).is_none());
        assert!(cfg.resolve_active_any(None).is_none());
        // The same for a provider that is no longer in the catalog.
        cfg.active_provider = Some("github-models".to_owned());
        assert!(cfg.resolve_active(None).is_none());
        assert!(cfg.resolve_active_any(None).is_none());
    }

    #[test]
    fn fake_wire_builds_fake_provider_not_http_client() {
        // D19 regression: WireKind::Fake must not construct an
        // OpenAI-compatible HTTP provider.
        let p = build_provider_for_wire(
            "fake",
            WireKind::Fake,
            String::new(),
            "http://127.0.0.1:9/v1".to_owned(),
            "fake-model".to_owned(),
            None,
        );
        assert_eq!(p.slug(), "fake");
        assert_eq!(p.default_model(), "fake-model");
    }
}
