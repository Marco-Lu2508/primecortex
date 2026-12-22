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

## Served-provider attribution, catalog pricing, idempotency (D7/D14/D6)

- **Served provider (D7):** `FallbackProvider` and
  `CredentialPoolProvider` tag every answered call with a leading
  `ProviderEvent::ServedBy { provider, model }` naming the child
  that actually served it. `UsageAccounting::observe` records the
  latest tag (`served_provider()`/`served_model()`); the agent loop
  carries it into `ModelStepFacts` and the eval trace records
  (`TurnTraceRecord::served_provider/served_model`). Cost and
  ledger attribution price the serving pair — a call a fallback
  served is never attributed to the (possibly cheaper) failed
  primary. The worker route is still appended last to every
  `chain()` as a last resort, but when it serves, the tag says so.
  Direct (unwrapped) providers emit no tag; consumers fall back to
  the provider's own slug/model.
- **Catalog pricing (D14):** no wire reports a dollar cost, so
  `primecortex_provider::cost::estimate_cost_usd` prices reported
  tokens from the models.dev catalog entry for the exact serving
  `(provider, model)` (`UsageAccounting::estimate_cost_usd` does
  the same over accumulated usage). Cache read+creation tokens
  price at `max(input, output)` (PROV-2). **Unknown is `None`,
  never `0`:** a missing catalog entry/price, an unreported token
  side, or a side without a catalog price all yield `None`, so
  spend is never under-reported by a fabricated zero. The one
  honest `Some(0.0)` is a reported all-zero call on a catalogued
  model.
- **Idempotency keys (D6):** one key per logical call is generated
  in `stream()` and reused verbatim across retries, on wires whose
  upstream documents dedupe:

  | Wire | Header |
  |---|---|
  | OpenAI-compatible chat, Responses, Anthropic Messages | `Idempotency-Key` |
  | Gemini, Bedrock Converse, Vertex (all sub-wires), Azure Foundry | none (unsupported) |

  Bedrock signing audit: Converse requests are SigV4-signed over a
  fixed header set; an unsigned extra header would pass signature
  validation but Converse has no idempotency semantics to consume
  it, so it would fake protection — none is sent. Unsupported
  wires send no header at all (documented in
  `primecortex_provider::idempotency`).

## Vertex token cache and OAuth refresh (D17/D16)

- **Vertex (D17):** OAuth tokens are cached process-wide in
  `VertexTokenCache`, keyed by a SHA-256 fingerprint of the
  credential material + token URI (raw secrets are never keys).
  Two provider instances with the same credentials fetch once;
  different credentials never share. A per-fingerprint lock held
  across the fetch (with cache re-check) collapses concurrent
  fetches across instances.
- **OAuth refresh (D16):** `refresh_oauth_token_and_store`
  reloads the token store before every refresh round, CAS-saves
  successes against the access token it read, and on a refresh
  error reloads before deciding — a concurrent refresher's
  rotated token is returned (or used for the next round) instead
  of surfacing the loser's `invalid_grant`; a rotated refresh
  token is never overwritten by a stale copy. `save()` is a
  locked merge-save: on-disk entries unknown to the snapshot
  survive, and an expired snapshot entry never overwrites a
  different live on-disk entry.

## By-design limitations (D8/D15/D18)

- **D8 — Gemini no-arg calls indistinguishable:** on object-arg
  wires (Gemini/Vertex-Gemini), an absent/null `functionCall.args`
  maps to `{}` exactly like a legitimate no-argument call. The
  malformed-arguments marker (`parse_tool_arguments`) applies to
  string-arg wires where truncation is observable; on Gemini the
  wire encoding itself uses absence for no-arg calls, so no honest
  marker exists. By design, documented here and in `gemini.rs`.
- **D15 — wire inference heuristics, explicit prefixes override:**
  Vertex (`infer_for_model`) and Azure Foundry still infer the
  wire from model/deployment names (substring rules). Arbitrary
  deployment names can hit the wrong wire; the explicit override
  is the prefix syntax — Azure `chat:`/`responses:`/`anthropic:`/
  `maas:`, and Vertex's publisher/model prefixes — which always
  wins over inference. A deployment-metadata API would be needed
  to remove heuristics; until then, name deployments unambiguously
  or use a prefix. Documented in `vertex.rs`/`azure_foundry.rs`.
- **D18 — env-keyed routing is the model:** routing-config builds
  read secrets from the route-named environment variables at build
  time (secrets never live in the routing file). Within that
  model: the Gemini routing build falls back to the
  `GEMINI_API_KEY`-family env defaults when the route key is
  empty, and the Bedrock routing build pairs a route-resolved
  access key id with the `AWS_*` secret env — the ambient env is
  the documented credential source for routing-built providers.
  The catalog path is explicit instead (stored keys; Vertex ADC
  only via `GOOGLE_APPLICATION_CREDENTIALS`). By design.

## What is NOT a provider feature

- No Batch API provider, no audio/transcription provider
  (`voice.transcribe` is a local whisper.cpp hook and `voice.speak`
  runs local espeak/piper/flite binaries — neither is a provider),
  no provider-side sandboxing (`code.exec` isolation is local — see
  `docs/THREAT-MODEL.md`). (Bedrock/Converse is a real wire now — see
  above — with the live-AWS boundary stated there.)

## Reasoning effort per API

| API | Highest level sent | Thinking text |
| --- | --- | --- |
| OpenAI and Azure Responses | `max` for GPT-5.6 and GPT-6, else `xhigh` | summary, when the model writes one |
| Chat Completions | `xhigh` | when the provider sends it |
| Anthropic (API key, Vertex AI, Azure) | `max` | summary |
| Gemini (API key, Vertex AI) | `xhigh` for 4 Neon, 4 Hydrogen and Helium, else `high` | summary |
| Muse on Vertex AI | `max` | none, the token count is shown |
| Mistral on Vertex AI, Bedrock Converse | no effort field | when the provider sends it |

The chat shows the mapping when a level is sent as another one. A model
without the chosen level uses its next lower one.

## Model search on Vertex AI

Candidates are the models Google lists for its own and for partner
publishers, the models.dev entries, and ids found before. Each one gets a
request on its chat URL that Vertex refuses before it generates anything
(no messages, or an output limit of -1). A 404 means the project cannot
call the model from its location, and it is left out; every other answer
keeps it.

To correct what PrimeCortex assumes about a model, replace its id in
`discovered-models.json` by an object. A new search keeps it:

```json
{ "id": "my-model", "reasoning_efforts": ["low", "high"], "reasoning_visibility": "encrypted_only" }
```
