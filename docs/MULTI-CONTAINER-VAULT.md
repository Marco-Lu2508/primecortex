# Multi-Container Shared Knowledge Vault & A2A

PrimeCortex ships with a **100% pure-Rust knowledge database & content-addressed versioning engine** (`crates/primecortex-vault`) — no SQLite, no external daemon, no Node/Python sidecars — plus an optional bridge to any standard **Git remote** (GitHub, GitLab, Gitea, self-hosted Git).

## Architecture

- **Pure-Rust Document & Graph DB (`RustVaultDb`)**: Stores Markdown notes (`infra`, `memory`, `skill`, `runbook`), tags, BM25 full-text index, and directed knowledge graph edges.
- **Pure-Rust Versioning (`VaultVcs`)**: SHA-256 content-addressed blobs, trees, commits, diffs, and rollbacks stored inside `.primecortex-vcs/`.
- **Optional Real Git Remote Sync**: Attach any Git repository (`POST /api/vault/remote` or UI *Workspace → Memory & Vault → Attach Git Remote*), then sync with `POST /api/vault/sync`, `vault.sync`, or `primecortex vault sync`. Internal binary caches (`.primecortex-db/`, `.primecortex-vcs/`) stay `.gitignore`d so the Git repo stays clean, human-readable Markdown (verified: `sync_with_git_remote` in `vcs.rs` writes both entries into the vault `.gitignore`, stages only allowlisted paths — never `add -A` — and aborts the sync on any pre-share secret-scan hit, so the ignore entries are belt-and-braces on top of the allowlist).
- **Authenticated team sync, fail-closed**: the `/api/team/*` endpoints require a configured Bearer token (`PRIMECORTEX_TEAM_TOKEN` shared secret or per-peer tokens, compared in constant time and resolved to a bound peer identity in `team_sync.rs`). With no token configured, sync stays disabled and every presentation is rejected — never silently trusted.
- **Automatic Prompt Digest**: Every agent turn automatically injects the most recent vault notes into the system prompt so all isolated containers stay up to date on infrastructure, conventions, and lessons learned.
- **Agent-to-Agent (A2A) Protocol**: Each container exposes `GET /.well-known/agent.json` and `POST /a2a` (`tasks/send`, `tasks/get`, `tasks/cancel`) and can discover/call peer instances using `a2a.discover` and `a2a.call`.

## Quick Start

```bash
PRIMECORTEX_WEB_TOKEN=change-me docker compose -f docker-compose.multi-agent.yml up -d
```

- **Ops agent UI**: `http://localhost:8765`
- **Dev agent UI**: `http://localhost:8766`
- **Verify A2A discovery**:
  ```bash
  primecortex a2a discover http://localhost:8765
  ```
- **Sync shared vault from CLI**:
  ```bash
  PRIMECORTEX_VAULT_DIR=/path/to/vault primecortex vault status
  PRIMECORTEX_VAULT_DIR=/path/to/vault primecortex vault sync
  ```
