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
  `_REASONING`, default `meta/muse-ember-1.1` / `max`).
- **Broken-config honesty:** when a routing config exists but a role
  cannot be built from it, `pick_provider_for_role` falls through to
  the env-live/fake path instead of failing every command; `doctor`
  reports the routing state.

## Provider-adjacent behaviour

- Retries: `primecortex-provider::retry` — exponential backoff + jitter
  for 429/5xx, configurable, testable via a sleeper seam.
- Usage: provider `Done` events carry prompt/completion tokens;
  `UsageAccounting` folds them into per-session totals. Providers that
  omit usage contribute 0 (budgets that count tokens under-count on
  such providers — see `primecortex-orchestrate::autonomous` docs).
- Model listing: `Provider::list_models` — OpenAI-compatible
  `GET /models` for the HTTP provider; honest `Unsupported` where a
  provider cannot list (`primecortex models`).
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
