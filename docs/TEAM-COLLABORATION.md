# PrimeCortex Team Collaboration & Shared Knowledge Base

PrimeCortex supports multi-user, multi-container team setups where every engineer runs their own isolated PrimeCortex instance (own workspace, own browser profile, own sessions) while all agents automatically share operational knowledge, infrastructure changes, runbooks, and learned insights in real time.

## How It Works

1. **Isolated Personal Containers:** Each teammate runs `primecortex web` (locally or via `docker-compose.team.yml`).
2. **Real-Time Team Knowledge Sync (`primecortex-vault::team_sync`):**
   - When Teammate A changes a network switch, firewall rule, or service config, their agent calls `team.share` (or the user posts via the Team Knowledge UI / `primecortex team share`).
   - The entry is committed into the local Pure-Rust Vault (BM25 + Knowledge Graph) and pushed over authenticated HTTP (`POST /api/team/knowledge`) to the configured Team Hub (`PRIMECORTEX_TEAM_HUB_URL`) or peer nodes (`PRIMECORTEX_TEAM_PEERS`). Authentication is fail-closed (`team_sync.rs`): with no shared `PRIMECORTEX_TEAM_TOKEN` (or per-peer tokens) configured, sync stays disabled and every request is rejected; entries whose author/node do not match the authenticated peer identity are refused, and secret-like content is blocked before sharing.
   - Every teammate's PrimeCortex instance automatically pulls updates in the background, mirrors them into its local Vault, and delivers a proactive Inbox notification (`[Team] ...`) so Teammate B's agent immediately knows what changed.

## Environment Variables

| Variable | Purpose |
|---|---|
| `PRIMECORTEX_TEAM_AUTHOR` | Teammate display name (e.g. `alice`) |
| `PRIMECORTEX_TEAM_NODE_ID` | Unique node/container id (e.g. `container-alice`) |
| `PRIMECORTEX_TEAM_HUB_URL` | Central Team Hub URL (e.g. `http://primecortex-hub:8765`) |
| `PRIMECORTEX_TEAM_PEERS` | Comma-separated peer URLs for direct P2P sync |
| `PRIMECORTEX_TEAM_TOKEN` | Shared Bearer secret for `/api/team/*` sync endpoints |

## CLI Commands

```bash
primecortex team status
primecortex team share --title "Core-Switch SW-01 Port 12 -> VLAN 40" --topic network --body "Moved uplink port 12 to management VLAN 40."
primecortex team recall "SW-01 VLAN"
primecortex team sync
```

## Docker Compose Fleet

```bash
export TEAM_SYNC_TOKEN="$(openssl rand -hex 24)"
docker compose -f docker-compose.team.yml up -d --build
```
