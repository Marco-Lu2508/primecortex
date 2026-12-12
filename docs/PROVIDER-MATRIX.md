# Provider matrix — what is real, what is not

Stand: checked against the tree (wave-6 transport merge, 2026-12-10).
Every claim below names the file/class that implements it; anything
not backed by code in this repo is marked **not implemented**. (This
rewrite replaces the older "Bedrock: not implemented" stand, which
predated the merge.)

## Wires (provider transports)

| Wire (`WireKind`) | Endpoint shape | Implementation | Live default? |
|---|---|---|---|
| `chat_completions` (default) | `POST /chat/completions`, SSE streaming | `primecortex-provider::openai_compatible::OpenAiCompatibleProvider` | **Yes** — the binary's env-live default (Muse Ember 1.1, reasoning `max`) |
| `responses` | `POST /responses`, SSE event streaming | `primecortex-provider::responses::ResponsesProvider` | No — available via routing config only |
| `messages` | `POST /v1/messages`, SSE streaming | `primecortex-provider::anthropic::AnthropicProvider` | No — available via routing config only |
| `fake` | in-process deterministic text | `primecortex-provider::fake::FakeProvider` | Offline default when no key/config (tests, `--fake`) |
| `bedrock` | `POST /model/{modelId}/converse-stream`, SigV4-signed, AWS event-stream framing | `primecortex-provider::bedrock::BedrockProvider` | No — via routing config (`wire = "bedrock"`) only |
| `gemini` | `POST /v1beta/models/{model}:streamGenerateContent?alt=sse`, SSE streaming | `primecortex-provider::gemini::GeminiProvider` | No — via routing config (`wire = "gemini"`) only |

- **Bedrock Converse: implemented, fixture-tested, not live-verified.**
  `WireKind::Bedrock` (`primecortex-provider::routing`) builds
  `primecortex-provider::bedrock::BedrockProvider` — the Converse
  stream endpoint with a hand-rolled SigV4 signer (credentials
  `AWS_ACCESS_KEY_ID`/`AWS_SECRET_ACCESS_KEY`/`AWS_SESSION_TOKEN`,
  region from the route or `AWS_REGION`/`AWS_DEFAULT_REGION`, default
  `us-east-1`; `api_key_env` is ignored for this wire). Event-stream
  frames map onto `ProviderEvent`s (text from `contentBlockDelta`,
  thinking from `reasoningContent`, assembled tool calls, `Done` with
  usage from `metadata.usage`). Tests are offline only: synthetic
  event-stream fixture bytes, the official AWS `get-vanilla` SigV4
  vector, and a loopback HTTP fixture for the signed request shape.
  **Honest boundary: no live-AWS verification has happened** — the
  transport is correct against fixtures/vectors, not proven against
  a real AWS account incl. region/model availability and IAM scope.
  A routing config naming an unknown wire still fails validation
  loudly instead of silently calling something else.
- **Gemini: implemented, fixture-tested only, not live-verified.**
  `WireKind::Gemini` (`primecortex-provider::routing`) builds
  `primecortex-provider::gemini::GeminiProvider` — the v1beta
  `streamGenerateContent?alt=sse` endpoint with the
  `x-goog-api-key` header (key from `GEMINI_API_KEY`, fallback
  `PRIMECORTEX_GEMINI_API_KEY`; a route's `api_key_env` naming a set
  variable, or an explicit route `base_url`, overrides the defaults;
  base URL also from `GEMINI_BASE_URL`). The request uses `contents`
  (`user`/`model` roles, `functionCall`/`functionResponse` parts, one
  `systemInstruction`), `tools.functionDeclarations`, and
  `generationConfig.maxOutputTokens`. Streamed chunks map onto
  `ProviderEvent`s over the shared SSE plumbing (text parts →
  `TextDelta`, `thought` parts → `ThinkingDelta`, function-call parts
  → `ToolCall`, `finishReason` → `Done` with `usageMetadata` counts).
  Tests are offline only: request-shape unit tests plus a loopback
  SSE fixture asserting the endpoint URL and auth header. **Honest
  boundaries: no live-Gemini verification has happened** — the wire
  is correct against fixture shapes, not proven against a real key,
  quota, or model availability. Further limits: function calls are
  emitted per streamed part (a server splitting one call's arguments
  across chunks surfaces partial calls, not a merged one);
  `response_format`, the prompt-cache env settings below, and
  `reasoning_effort` are not sent on this wire (documented
  omissions, never faked fields); a missing key fails loudly at
  first use naming the env vars, exactly like Bedrock.
- Embeddings live in `primecortex-provider::embeddings` (`Embedder`
  trait + deterministic `FakeEmbedder` + OpenAI-compatible client) for
  hybrid memory recall; they are a separate trait from `Provider` and
  are not a chat wire.

## Routing load (role routing)

- Library: `primecortex-provider::routing::{RoutingConfig,
  ProviderRegistry, RoleRoute, ProviderRoute, WireKind}`.
- Roles: `planner`, `worker`, `reviewer`, `compactor`, `embedder`.
  Unconfigured roles resolve to the **worker route** (ordered
  fallbacks, with the worker route appended last by
  `RoutingTable::route_chain`, so a misconfigured role still lands
  somewhere real instead of failing loudly on typos).
- TOML config: `RoutingConfig::from_toml` / `to_toml`, providers keyed
  by slug; secrets never live in the file — `api_key_env` names the
  environment variable read at build time.
- **Binary wiring (corrected vs. older README text):** the binary
  *does* load a routing config when one is present
  (`--config` / `$PRIMECORTEX_CONFIG`, `routing_config()` in
  `crates/primecortex-cli/src/main.rs`) and builds per-role providers
  through `ProviderRegistry`. `PRIMECORTEX_MODEL`/`_BASE_URL`/
  `_PROVIDER`/`_REASONING` are layered onto the worker route
  afterwards (`apply_env_overrides`). Without a config file the
  binary uses the single env-resolved endpoint
  (`PRIMECORTEX_BASE_URL`/`_API_KEY`/`_MODEL`/`_PROVIDER`/
  `_REASONING`, default `anthropic/claude-sonnet-4` / `max`).
- **Broken-config honesty:** when a routing config exists but a role
  cannot be built from it, `pick_provider_for_role` falls through to
  the env-live/fake path instead of failing every command; `doctor`
  reports the routing state.

## Prompt caching (explicit, env-gated, off by default)

Generic standard env vars, read once at provider construction
(`Provider::new`/`with_seams`, same pattern as `SSL_CERT_FILE`); the
cache key is a routing hint, not a credential, and is never logged.
**Unset = no field is written at all**, so default request bodies stay
bit-identical to before this feature.

| Wire | Env | Wire field |
|---|---|---|
| `chat_completions` | `PRIMECORTEX_PROMPT_CACHE_KEY=<non-empty>` | `prompt_cache_key` (string) in the request body |
| `responses` | `PRIMECORTEX_PROMPT_CACHE_KEY=<non-empty>` | `prompt_cache_key` (string) in the request body |
| `messages` (Anthropic) | `PRIMECORTEX_PROMPT_CACHE=1` (exactly `1`) | `cache_control: {"type": "ephemeral"}` on the system block (block form) and on the first tool definition |
| `bedrock` / `gemini` / `fake` | — | not sent (no field mapped on these wires) |

## Structured outputs (`CompletionRequest::response_format`)

`CompletionRequest.response_format: Option<serde_json::Value>`
(default `None` = field absent, bit-stable bodies):

- `chat_completions`: written verbatim as `response_format`.
- `responses`: written verbatim as `text.format`.
- A strict `json_schema` object therefore travels **unchanged** on
  both wires — this layer never reshapes, validates, or invents a
  schema; the caller owns the value and the endpoint owns rejecting
  it.
- `messages` (Anthropic): **Unsupported — honestly ignored.** The
  Messages API has no `response_format` field (structured output
  there goes through tool schemas), so nothing is faked onto the
  wire; the value is dropped and the limitation is documented in
  `primecortex-provider::anthropic`.
- `bedrock` / `gemini` / `fake`: not sent (no mapping on these wires).

## Capability probes (library functions)

`primecortex-provider::probe` (also re-exported at the crate root):

- `probe_openai_models(base_url, api_key) -> Vec<String>` —
  `GET {base}/models` on an OpenAI-compatible endpoint; returns the
  advertised model ids. Bearer auth only when a non-empty key is
  passed.
- `probe_ollama(base_url) -> Vec<OllamaModelInfo{name, capabilities}>`
  — `GET {base}/api/tags`, then `POST {base}/api/show` per model for
  its reported `capabilities` (`tools`, `embedding`, ... when the
  server reports them).

Honest failure semantics: a failed probe is an `Err` carrying the
reason (status/transport/parse) — never a panic, never an empty
result pretending success. The one deliberate degradation: a model
whose `/api/show` call fails still appears in `probe_ollama`'s result
with an empty capability list (the tag listing is ground truth for
which models exist). No retries, no caching — each call is a fresh
question. Tests run against loopback fixtures only.

## Provider-adjacent behaviour

- Retries: `primecortex-provider::retry` — exponential backoff + jitter
  for 429/5xx, configurable, testable via a sleeper seam.
- Usage: provider `Done` events carry prompt/completion tokens;
  `UsageAccounting` folds them into per-session totals. Providers that
  omit usage contribute 0 (budgets that count tokens under-count on
  such providers — see `primecortex-orchestrate::autonomous` docs).
- Model listing: `Provider::list_models` — OpenAI-compatible
  `GET /models` for the HTTP provider; honest `Unsupported` where a
  provider cannot list (`primecortex models`). Standalone endpoint
  probes without a configured provider live in
  `primecortex-provider::probe` (see "Capability probes" above).
- Timeouts: per-request timeouts on the HTTP providers; the exact
  value is config-driven (`OpenAiCompatibleConfig`/`ResponsesConfig`/
  `AnthropicProvider` config structs), not a hidden global.

## What is NOT a provider feature

- No Batch API provider, no audio/transcription provider
  (`voice.transcribe` is a local whisper.cpp hook and `voice.speak`
  runs local espeak/piper/flite binaries — neither is a provider),
  no provider-side sandboxing (`code.exec` isolation is local — see
  `docs/THREAT-MODEL.md`). (Bedrock/Converse is a real wire now — see
  above — with the live-AWS boundary stated there.)
