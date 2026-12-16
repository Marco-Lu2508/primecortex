//! Multi-container Team Collaboration & Shared Knowledge Sync (`team_sync`).
//!
//! Each team member runs their own isolated PrimeCortex instance or Docker
//! container with their own workspace and browser profile while automatically
//! synchronizing infrastructure changes, operational notes, runbooks, and
//! learned skills across the whole team (Hub or Peer-to-Peer over HTTP/JSON).

use crate::tools::SharedVault;
use async_trait::async_trait;
use primecortex_tools::{Tool, ToolContext, ToolRegistry};
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Lifecycle state of a shared team knowledge entry.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TeamKnowledgeStatus {
    /// Current live operational truth / active runbook.
    #[default]
    Active,
    /// Historical incident / issue that was resolved (kept for troubleshooting reference, clearly flagged).
    Resolved,
    /// Outdated entry replaced by a newer entry (excluded from default current-state recall).
    Superseded,
}

impl TeamKnowledgeStatus {
    /// Parse a user-supplied status string (`active` | `resolved` | `superseded`).
    #[must_use]
    pub fn parse_lossy(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "active" => Some(Self::Active),
            "resolved" => Some(Self::Resolved),
            "superseded" => Some(Self::Superseded),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Resolved => "resolved",
            Self::Superseded => "superseded",
        }
    }
}

/// One synchronized team knowledge entry (e.g. a switch/VLAN change, incident note, or learned solution).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TeamKnowledgeEntry {
    pub id: String,
    pub path: String,
    pub title: String,
    pub topic: String,
    pub body: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub author: String,
    pub node_id: String,
    pub updated_at_unix: i64,
    pub sha256: String,
    /// Lifecycle state (`active`, `resolved`, or `superseded`).
    #[serde(default)]
    pub status: TeamKnowledgeStatus,
    /// Optional unix timestamp when a human/agent last verified this entry is accurate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_at_unix: Option<i64>,
    /// Optional entry id that replaced this one when `status == Superseded`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
}

/// Pre-share secret scanner: detects private keys, API keys, Bearer/JWT tokens, and obvious
/// hardcoded password/secret assignments before content can leave a local node or enter shared
/// team storage. Returns a short reason string if blocked.
#[must_use]
pub fn scan_for_secrets(text: &str) -> Option<&'static str> {
    if text.contains("-----BEGIN ") && text.contains("PRIVATE KEY-----") {
        return Some("PEM private key block detected");
    }
    // High-confidence vendor API key / token prefixes
    const PREFIXES: &[(&str, &str)] = &[
        ("sk-proj-", "OpenAI project API key detected"),
        ("sk-ant-", "Anthropic API key detected"),
        ("sk_live_", "Stripe live secret key detected"),
        ("rk_live_", "Stripe restricted live key detected"),
        ("ghp_", "GitHub personal access token detected"),
        ("gho_", "GitHub OAuth token detected"),
        ("ghs_", "GitHub server token detected"),
        ("github_pat_", "GitHub fine-grained PAT detected"),
        ("glpat-", "GitLab personal access token detected"),
        ("xoxb-", "Slack bot token detected"),
        ("xoxp-", "Slack user token detected"),
        ("xoxa-", "Slack app token detected"),
        ("xoxr-", "Slack refresh token detected"),
        ("AIza", "Google API key detected"),
        ("AKIA", "AWS access key id detected"),
        ("ASIA", "AWS temporary access key id detected"),
        ("SG.", "SendGrid API key detected"),
        ("npm_", "npm access token detected"),
    ];
    for &(prefix, reason) in PREFIXES {
        for (idx, _) in text.match_indices(prefix) {
            // SAFETY-UTF8: `idx` comes from `match_indices` on `text`.
            #[allow(clippy::string_slice)]
            let after = &text[idx + prefix.len()..];
            let token_len = after
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || matches!(*b, b'_' | b'-' | b'.'))
                .count();
            // Avoid short false positives like "AKIA" in prose or "SG." in "SG.1"
            let min_len = match prefix {
                "AKIA" | "ASIA" => 16,
                "AIza" => 30,
                "SG." => 20,
                _ => 12,
            };
            let prev_ok = idx == 0 || !text.as_bytes()[idx - 1].is_ascii_alphanumeric();
            if prev_ok && token_len >= min_len {
                return Some(reason);
            }
        }
    }
    // Generic OpenAI-style `sk-<>=20 chars>`
    for (idx, _) in text.match_indices("sk-") {
        let prev_ok = idx == 0 || !text.as_bytes()[idx - 1].is_ascii_alphanumeric();
        // SAFETY-UTF8: `idx + 3` crosses the ASCII `sk-` matched by
        // `match_indices` on `text`.
        #[allow(clippy::string_slice)]
        let after = &text[idx + 3..];
        let token_len = after
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(*b, b'_' | b'-'))
            .count();
        if prev_ok && token_len >= 20 {
            return Some("API secret key (`sk-...`) detected");
        }
    }
    // JWT (`eyJ... . eyJ... . ...`) or `Bearer <long-token>`
    for tok in text.split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';')) {
        let trimmed = tok.trim();
        if trimmed.starts_with("eyJ") {
            let parts: Vec<&str> = trimmed.split('.').collect();
            if parts.len() == 3
                && parts[0].len() >= 10
                && parts[1].len() >= 10
                && parts[2].len() >= 10
                && parts.iter().all(|p| {
                    p.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                })
            {
                return Some("JWT token detected");
            }
        }
    }
    let lower = text.to_ascii_lowercase();
    // Every Bearer occurrence is checked: a leading placeholder
    // (`Bearer ***`) must not mask a later real token.
    for (pos, _) in lower.match_indices("bearer ") {
        // SAFETY-UTF8: `lower` is a byte-length-preserving ASCII
        // lowercase copy; `pos + 7` indexes the same offsets in `text`.
        #[allow(clippy::string_slice)]
        let rest = text[pos + 7..].trim_start();
        let tlen = rest
            .bytes()
            .take_while(|b| {
                b.is_ascii_alphanumeric() || matches!(*b, b'.' | b'-' | b'_' | b'+' | b'/' | b'=')
            })
            .count();
        // SAFETY-UTF8: `tlen` counts ASCII token bytes from `rest`
        // start, so `rest[..tlen]` ends on a boundary.
        #[allow(clippy::string_slice)]
        let sample = &rest[..tlen].to_ascii_lowercase();
        let is_placeholder = sample.is_empty()
            || sample.starts_with("${")
            || sample.contains("your_")
            || sample.contains("example")
            || sample.contains("placeholder")
            || sample.contains("redacted")
            || sample.starts_with('<');
        if tlen >= 20 && !is_placeholder {
            return Some("Bearer authorization token detected");
        }
    }
    // HTTP Basic credentials (`Authorization: Basic ***
    for (pos, _) in lower.match_indices("basic ") {
        // SAFETY-UTF8: as above (`basic ` is 6 ASCII bytes).
        #[allow(clippy::string_slice)]
        let rest = text[pos + 6..].trim_start();
        let tlen = rest
            .bytes()
            .take_while(|b| {
                b.is_ascii_alphanumeric() || matches!(*b, b'+' | b'/' | b'=' | b'-' | b'_')
            })
            .count();
        // SAFETY-UTF8: `tlen` counts ASCII token bytes from `rest`
        // start, so `rest[..tlen]` ends on a boundary.
        #[allow(clippy::string_slice)]
        let sample = &rest[..tlen].to_ascii_lowercase();
        let is_placeholder = sample.is_empty()
            || sample.starts_with("${")
            || sample.contains("your_")
            || sample.contains("example")
            || sample.contains("placeholder")
            || sample.contains("redacted")
            || sample.starts_with('<')
            || sample.chars().all(|c| c == '*' || c == 'x');
        if tlen >= 20 && !is_placeholder {
            return Some("Basic authorization credential detected");
        }
    }
    // Credentialed URLs (`scheme://user:password@host/...`).
    for (idx, _) in text.match_indices("://") {
        // SAFETY-UTF8: `idx + 3` crosses the ASCII `://` matched by
        // `match_indices` on `text`.
        #[allow(clippy::string_slice)]
        let rest = &text[idx + 3..];
        let authority: String = rest
            .chars()
            .take_while(|c| !matches!(c, '/' | '?' | '#' | '"' | '\'' | '`' | ' ' | '\t'))
            .collect();
        if let Some((userinfo, _host)) = authority.rsplit_once('@')
            && let Some((_user, pass)) = userinfo.split_once(':')
        {
            let p = pass.trim();
            let pl = p.to_ascii_lowercase();
            let is_placeholder = p.is_empty()
                || p.starts_with("${")
                || p.starts_with('<')
                || pl.contains("example")
                || pl.contains("redacted")
                || pl.contains("placeholder")
                || pl.contains("your_")
                || p.chars().all(|c| c == '*');
            if !is_placeholder {
                return Some("credentialed URL (user:password@host) detected");
            }
        }
    }
    // Obvious hardcoded credential assignments (`password = ...`, `api_key: ...`, `client_secret=...`)
    for line in text.lines() {
        let l = line.trim();
        let ll = l.to_ascii_lowercase();
        for kw in [
            "password",
            "passwd",
            "api_key",
            "apikey",
            "api_secret",
            "access_token",
            "auth_token",
            "refresh_token",
            "client_secret",
            "secret_key",
            "private_key",
            "access_key",
            "database_url",
            "db_url",
            "connection_string",
            "conn_string",
            "secret",
        ] {
            if let Some(kpos) = ll.find(kw) {
                // Skip spaces and the quote characters JSON uses
                // (`"api_key": "value"`) before the separator.
                // SAFETY-UTF8: `ll` is a byte-length-preserving ASCII
                // lowercase copy of `l`; indices transfer to `l`.
                #[allow(clippy::string_slice)]
                let after = l[kpos + kw.len()..].trim_start_matches([' ', '\t', '"', '\'', '`']);
                let sep = after.starts_with('=') || after.starts_with(':');
                if !sep {
                    continue;
                }
                // SAFETY-UTF8: `after` starts with ASCII `=`/`:`.
                #[allow(clippy::string_slice)]
                let raw_val = after[1..]
                    .trim_start()
                    .trim_start_matches([' ', '\t', '"', '\'', '`']);
                let val_end = raw_val
                    .find(['"', '\'', ',', ';', '}', ']'].as_slice())
                    .unwrap_or(raw_val.len());
                // SAFETY-UTF8: `val_end` is a boundary in `raw_val`
                // per `find` (or its length).
                #[allow(clippy::string_slice)]
                let val = raw_val[..val_end]
                    .trim()
                    .trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | ',' | ';'));
                let vlow = val.to_ascii_lowercase();
                let placeholder = val.len() < 8
                    || val.starts_with("${")
                    || val.starts_with('$')
                    || val.starts_with('<')
                    || val.contains("redacted")
                    || val.contains("changeme")
                    || val.contains("example")
                    || val.contains("placeholder")
                    || val.contains("your_")
                    || val.chars().all(|c| c == '*' || c == '•' || c == 'x');
                if !placeholder && !vlow.starts_with("env:") && !val.contains(' ') {
                    return Some("hardcoded password/secret assignment detected");
                }
            }
        }
    }
    None
}

/// Maximum accepted clock skew (seconds) for incoming entry timestamps.
pub const MAX_CLOCK_SKEW_SECS: i64 = 300;

/// One per-peer bearer token bound to a fixed author/node identity.
///
/// Entries presented under this token must claim exactly this
/// `author` and `node_id`; anything else is rejected on ingest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerToken {
    /// Bearer token value.
    pub token: String,
    /// Author identity this token is bound to.
    pub author: String,
    /// Node identity this token is bound to.
    pub node_id: String,
}

/// One outbound credential for a specific sync target (hub or peer
/// base URL). Selected per target when pushing/pulling: a
/// per-peer-only deployment can present the credential that target
/// expects instead of only the shared token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerTargetToken {
    /// Target base URL this credential applies to (trailing slashes ignored).
    pub url: String,
    /// Bearer token presented to that target.
    pub token: String,
}

/// Authenticated peer identity resolved from a presented bearer token.
/// `Some` fields mean the token is a per-peer token binding entries
/// to that identity. Both fields `None` means the single shared
/// token matched: supported as one shared identity, but it cannot
/// distinguish authors, so no author/node binding is enforced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerIdentity {
    /// Bound author (`None` for the shared token).
    pub author: Option<String>,
    /// Bound node id (`None` for the shared token).
    pub node_id: Option<String>,
}

impl PeerIdentity {
    /// Whether this identity carries an author/node binding.
    #[must_use]
    pub fn is_bound(&self) -> bool {
        self.author.is_some() || self.node_id.is_some()
    }
}

/// Recompute the canonical content hash of an entry. The hash
/// covers *every* field (`id`, `path`, `title`, `topic`, `body`,
/// `tags`, `author`, `node_id`, `status`, `updated_at_unix`,
/// `verified_at_unix`, `superseded_by`) via a length-prefixed
/// encoding, so tampering with any field — replaying an entry
/// under a different id/path, forging verification timestamps, or
/// inflating `updated_at_unix` to win last-write-wins — is
/// detected on ingest. (This changes the hash domain from older
/// builds; local stores are rehashed on open, see `TeamSyncStore::open`.)
/// Ingest recomputes and rejects mismatches; publishers use the
/// same form.
#[must_use]
pub fn compute_entry_hash(entry: &TeamKnowledgeEntry) -> String {
    fn push_field(buf: &mut String, value: &str) {
        buf.push_str(&value.len().to_string());
        buf.push(':');
        buf.push_str(value);
        buf.push('\n');
    }
    let mut buf = String::new();
    let fields: Vec<String> = vec![
        entry.id.clone(),
        entry.path.clone(),
        entry.title.clone(),
        entry.topic.clone(),
        entry.body.clone(),
        entry.author.clone(),
        entry.node_id.clone(),
        entry.status.as_str().to_owned(),
        entry.updated_at_unix.to_string(),
        entry
            .verified_at_unix
            .map_or_else(String::new, |v| v.to_string()),
        entry.superseded_by.clone().unwrap_or_default(),
        entry.tags.len().to_string(),
    ];
    for value in &fields {
        push_field(&mut buf, value);
    }
    for tag in &entry.tags {
        push_field(&mut buf, tag);
    }
    sha256_hex(&buf)
}

/// Select the outbound credential for `target` from a config
/// snapshot: exact per-target entry first, then the shared token.
fn select_outbound_token(cfg: &TeamSyncConfig, target: &str) -> Option<String> {
    let base = target.trim_end_matches('/');
    for entry in &cfg.target_tokens {
        if entry.url.trim_end_matches('/').trim() == base && !entry.token.trim().is_empty() {
            return Some(entry.token.clone());
        }
    }
    cfg.token.clone().filter(|s| !s.trim().is_empty())
}

/// Constant-time-ish token comparison via SHA-256 digests: both
/// sides are hashed first (fixed-length output), then compared in a
/// fixed 32-iteration xor fold. Never compares raw strings with `==`.
#[must_use]
pub(crate) fn tokens_match(presented: &str, expected: &str) -> bool {
    let mut a = Sha256::new();
    a.update(presented.as_bytes());
    let da = a.finalize();
    let mut b = Sha256::new();
    b.update(expected.as_bytes());
    let db = b.finalize();
    let mut diff: u8 = 0;
    for i in 0..32 {
        diff |= da[i] ^ db[i];
    }
    diff == 0
}

/// Parse `PRIMECORTEX_TEAM_PEER_TOKENS` (`token|author|node;...`).
/// Malformed segments are skipped.
#[must_use]
pub fn parse_peer_tokens_env(raw: &str) -> Vec<PeerToken> {
    let mut out = Vec::new();
    for seg in raw.split(';') {
        let mut parts = seg.split('|');
        let (Some(token), Some(author), Some(node_id)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let token = token.trim();
        let author = author.trim();
        let node_id = node_id.trim();
        if !token.is_empty() && !author.is_empty() && !node_id.is_empty() {
            out.push(PeerToken {
                token: token.to_owned(),
                author: author.to_owned(),
                node_id: node_id.to_owned(),
            });
        }
    }
    out
}

/// Persisted configuration for team knowledge synchronization (`<data_dir>/team-sync.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamSyncConfig {
    /// Display name of this user/teammate (e.g. "alice", "ops-lead").
    pub author: String,
    /// Unique identifier for this container/host node.
    pub node_id: String,
    /// Optional central Team Knowledge Hub URL (e.g. `http://primecortex-hub:8765`).
    #[serde(default)]
    pub hub_url: Option<String>,
    /// Optional peer PrimeCortex URLs for direct P2P sync.
    #[serde(default)]
    pub peers: Vec<String>,
    /// Shared bearer secret protecting `/api/team/*` sync calls.
    #[serde(default)]
    pub token: Option<String>,
    /// Per-peer bearer tokens bound to fixed author/node identities.
    /// A peer token takes precedence over the shared token for
    /// identity binding; both may be configured.
    #[serde(default)]
    pub peer_tokens: Vec<PeerToken>,
    /// Outbound per-target credentials (`url` -> bearer token),
    /// selected per sync target before falling back to `token`.
    #[serde(default)]
    pub target_tokens: Vec<PeerTargetToken>,
    /// Whether automatic background sync & push-on-write is enabled.
    #[serde(default = "default_true")]
    pub auto_sync: bool,
    /// Last successful sync unix timestamp.
    #[serde(default)]
    pub last_sync_unix: i64,
}

fn default_true() -> bool {
    true
}

impl Default for TeamSyncConfig {
    fn default() -> Self {
        let host = std::env::var("HOSTNAME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "node-local".to_owned());
        Self {
            author: std::env::var("PRIMECORTEX_TEAM_AUTHOR")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| host.clone()),
            node_id: std::env::var("PRIMECORTEX_TEAM_NODE_ID")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(host),
            hub_url: std::env::var("PRIMECORTEX_TEAM_HUB_URL")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            peers: std::env::var("PRIMECORTEX_TEAM_PEERS")
                .ok()
                .map(|raw| {
                    raw.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
            token: std::env::var("PRIMECORTEX_TEAM_TOKEN")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            peer_tokens: std::env::var("PRIMECORTEX_TEAM_PEER_TOKENS")
                .map(|s| parse_peer_tokens_env(&s))
                .unwrap_or_default(),
            target_tokens: Vec::new(),
            auto_sync: true,
            last_sync_unix: 0,
        }
    }
}

/// Sanitized view of `TeamSyncConfig` (masks the shared token).
#[derive(Debug, Clone, Serialize)]
pub struct TeamSyncStatus {
    pub author: String,
    pub node_id: String,
    pub hub_url: Option<String>,
    pub peers: Vec<String>,
    pub has_token: bool,
    /// Number of per-peer tokens configured (values never exposed).
    pub peer_token_count: usize,
    pub auto_sync: bool,
    pub last_sync_unix: i64,
    pub entry_count: usize,
}

/// Result of one bidirectional sync round with hub/peers.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TeamSyncReport {
    pub pushed: usize,
    pub pulled: usize,
    pub total_entries: usize,
    pub synced_targets: Vec<String>,
    pub errors: Vec<String>,
}

/// Pure-Rust shared team knowledge store backed by `<data_dir>/team-knowledge.json`
/// and mirrored into the local `SharedVault` (BM25 + Knowledge Graph + VCS).
#[derive(Clone)]
pub struct TeamSyncStore {
    data_dir: PathBuf,
    vault: Option<SharedVault>,
    cfg: Arc<Mutex<TeamSyncConfig>>,
    entries: Arc<Mutex<BTreeMap<String, TeamKnowledgeEntry>>>,
}

impl TeamSyncStore {
    /// Open or initialize the team sync store under `data_dir`, optionally linked to `vault`.
    pub fn open(data_dir: impl AsRef<Path>, vault: Option<SharedVault>) -> Result<Self> {
        let data_dir = data_dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&data_dir).map_err(|e| {
            PrimeCortexError::Storage(format!("team sync mkdir {}: {e}", data_dir.display()))
        })?;
        let cfg_path = data_dir.join("team-sync.json");
        let mut cfg: TeamSyncConfig = load_json_or_default(&cfg_path, TeamSyncConfig::default())?;
        // Always honour explicit environment overrides (ideal for Docker Compose fleets).
        if let Ok(hub) = std::env::var("PRIMECORTEX_TEAM_HUB_URL")
            && !hub.trim().is_empty()
        {
            cfg.hub_url = Some(hub.trim().to_owned());
        }
        if let Ok(nid) = std::env::var("PRIMECORTEX_TEAM_NODE_ID")
            && !nid.trim().is_empty()
        {
            cfg.node_id = nid.trim().to_owned();
        }
        if let Ok(auth) = std::env::var("PRIMECORTEX_TEAM_AUTHOR")
            && !auth.trim().is_empty()
        {
            cfg.author = auth.trim().to_owned();
        }
        if let Ok(tok) = std::env::var("PRIMECORTEX_TEAM_TOKEN")
            && !tok.trim().is_empty()
        {
            cfg.token = Some(tok.trim().to_owned());
        }
        if let Ok(peers_env) = std::env::var("PRIMECORTEX_TEAM_PEER_TOKENS")
            && !peers_env.trim().is_empty()
        {
            cfg.peer_tokens = parse_peer_tokens_env(&peers_env);
        }

        let entries_path = data_dir.join("team-knowledge.json");
        let list: Vec<TeamKnowledgeEntry> = load_json_or_default(&entries_path, Vec::new())?;
        let mut map = BTreeMap::new();
        let mut migrated = false;
        for mut item in list {
            // Migrate legacy-format hashes: recompute over all
            // fields so the local store matches the current hash
            // domain (the file itself is local/trusted).
            let recomputed = compute_entry_hash(&item);
            if recomputed != item.sha256 {
                item.sha256 = recomputed;
                migrated = true;
            }
            map.insert(item.id.clone(), item);
        }
        let store = Self {
            data_dir,
            vault,
            cfg: Arc::new(Mutex::new(cfg)),
            entries: Arc::new(Mutex::new(map)),
        };
        if migrated {
            let guard = store
                .entries
                .lock()
                .map_err(|_| PrimeCortexError::Storage("team entries lock poisoned".into()))?;
            store.save_entries_locked(&guard)?;
        }
        Ok(store)
    }

    /// Return sanitized sync status for UI/CLI.
    #[must_use]
    pub fn status(&self) -> TeamSyncStatus {
        let cfg = self.cfg.lock().map(|g| g.clone()).unwrap_or_default();
        let entry_count = self.entries.lock().map(|g| g.len()).unwrap_or(0);
        TeamSyncStatus {
            author: cfg.author,
            node_id: cfg.node_id,
            hub_url: cfg.hub_url,
            peers: cfg.peers,
            has_token: cfg.token.as_deref().is_some_and(|s| !s.is_empty())
                || !cfg.peer_tokens.is_empty()
                || !cfg.target_tokens.is_empty(),
            peer_token_count: cfg.peer_tokens.len(),
            auto_sync: cfg.auto_sync,
            last_sync_unix: cfg.last_sync_unix,
            entry_count,
        }
    }

    /// Update configuration and persist atomically (`0o600` on Unix).
    pub fn update_config(
        &self,
        author: Option<String>,
        node_id: Option<String>,
        hub_url: Option<String>,
        peers: Option<Vec<String>>,
        token: Option<String>,
        auto_sync: Option<bool>,
    ) -> Result<TeamSyncStatus> {
        {
            let mut g = self
                .cfg
                .lock()
                .map_err(|_| PrimeCortexError::Storage("team cfg lock poisoned".into()))?;
            if let Some(a) = author.filter(|s| !s.trim().is_empty()) {
                g.author = a.trim().to_owned();
            }
            if let Some(n) = node_id.filter(|s| !s.trim().is_empty()) {
                g.node_id = n.trim().to_owned();
            }
            if let Some(h) = hub_url {
                let t = h.trim().to_owned();
                g.hub_url = if t.is_empty() { None } else { Some(t) };
            }
            if let Some(p) = peers {
                g.peers = p
                    .into_iter()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
            if let Some(t) = token {
                let tr = t.trim().to_owned();
                g.token = if tr.is_empty() { None } else { Some(tr) };
            }
            if let Some(as_) = auto_sync {
                g.auto_sync = as_;
            }
            self.save_cfg_locked(&g)?;
        }
        Ok(self.status())
    }

    /// Replace the per-peer token map and persist it. Empty values
    /// inside entries are dropped.
    pub fn update_peer_tokens(&self, peer_tokens: Vec<PeerToken>) -> Result<TeamSyncStatus> {
        {
            let mut g = self
                .cfg
                .lock()
                .map_err(|_| PrimeCortexError::Storage("team cfg lock poisoned".into()))?;
            g.peer_tokens = peer_tokens
                .into_iter()
                .filter(|p| {
                    !p.token.trim().is_empty()
                        && !p.author.trim().is_empty()
                        && !p.node_id.trim().is_empty()
                })
                .collect();
            self.save_cfg_locked(&g)?;
        }
        Ok(self.status())
    }

    /// Replace the outbound per-target credential map and persist
    /// it. Entries with an empty URL or token are dropped.
    pub fn update_target_tokens(
        &self,
        target_tokens: Vec<PeerTargetToken>,
    ) -> Result<TeamSyncStatus> {
        {
            let mut g = self
                .cfg
                .lock()
                .map_err(|_| PrimeCortexError::Storage("team cfg lock poisoned".into()))?;
            g.target_tokens = target_tokens
                .into_iter()
                .filter(|t| !t.token.trim().is_empty() && !t.url.trim().is_empty())
                .collect();
            self.save_cfg_locked(&g)?;
        }
        Ok(self.status())
    }

    /// Select the outbound bearer credential for `target`: an exact
    /// per-target credential if configured, otherwise the shared
    /// token. `None` means no credential is configured for that
    /// target (sync to it must fail closed, not go unauthenticated).
    #[must_use]
    pub fn outbound_token_for(&self, target: &str) -> Option<String> {
        let cfg = self.cfg.lock().map(|g| g.clone()).unwrap_or_default();
        select_outbound_token(&cfg, target)
    }

    /// Verify bearer token on incoming `/api/team/*` requests.
    ///
    /// Fail-closed: when no token (shared or per-peer) is configured,
    /// sync is disabled and every presentation is rejected — callers
    /// should surface "team sync token not configured" rather than
    /// silently trusting callers. Comparison is constant-time via
    /// digest compare (see [`tokens_match`]).
    #[must_use]
    pub fn verify_token(&self, presented: Option<&str>) -> bool {
        self.authenticate_token(presented).is_some()
    }

    /// Whether any sync token (shared or per-peer) is configured.
    /// `false` means team sync must stay disabled (fail-closed).
    #[must_use]
    pub fn sync_configured(&self) -> bool {
        let cfg = self.cfg.lock().map(|g| g.clone()).unwrap_or_default();
        cfg.token.as_deref().is_some_and(|s| !s.is_empty())
            || !cfg.peer_tokens.is_empty()
            || !cfg.target_tokens.is_empty()
    }

    /// Resolve a presented bearer token to its peer identity.
    ///
    /// Per-peer tokens resolve to their bound author/node; the single
    /// shared token resolves to an unbound (shared) identity. `None`
    /// (no match, or no token configured) remains `None` — callers
    /// must treat that as unauthenticated, never as trusted.
    #[must_use]
    pub fn authenticate_token(&self, presented: Option<&str>) -> Option<PeerIdentity> {
        let presented = presented.filter(|s| !s.is_empty())?;
        let cfg = self.cfg.lock().ok()?.clone();
        let mut peer_match: Option<PeerIdentity> = None;
        for peer in &cfg.peer_tokens {
            if peer_match.is_none() && tokens_match(presented, &peer.token) {
                peer_match = Some(PeerIdentity {
                    author: Some(peer.author.clone()),
                    node_id: Some(peer.node_id.clone()),
                });
            }
        }
        if let Some(identity) = peer_match {
            return Some(identity);
        }
        let shared = cfg.token.as_deref().filter(|s| !s.is_empty())?;
        if tokens_match(presented, shared) {
            Some(PeerIdentity {
                author: None,
                node_id: None,
            })
        } else {
            None
        }
    }

    /// Publish a new or updated team knowledge entry locally (and mirror into the local vault).
    /// Blocks automatically if `title` or `body` contains a detected secret/credential.
    pub fn publish_local(
        &self,
        title: &str,
        topic: &str,
        body: &str,
        tags: Vec<String>,
        explicit_author: Option<&str>,
    ) -> Result<TeamKnowledgeEntry> {
        self.publish_local_with_meta(
            title,
            topic,
            body,
            tags,
            explicit_author,
            TeamKnowledgeStatus::Active,
            None,
            None,
        )
    }

    /// Publish with explicit lifecycle status, optional verification timestamp, and `superseded_by`.
    ///
    /// This is the *local/trusted* path (own CLI/agent). Remote
    /// callers arriving over HTTP must use
    /// [`publish_local_as`](Self::publish_local_as) so a bound
    /// per-peer identity pins `author`/`node_id`.
    #[allow(clippy::too_many_arguments)]
    pub fn publish_local_with_meta(
        &self,
        title: &str,
        topic: &str,
        body: &str,
        tags: Vec<String>,
        explicit_author: Option<&str>,
        status: TeamKnowledgeStatus,
        verified_at_unix: Option<i64>,
        superseded_by: Option<String>,
    ) -> Result<TeamKnowledgeEntry> {
        self.publish_inner(
            title,
            topic,
            body,
            tags,
            explicit_author,
            status,
            verified_at_unix,
            superseded_by,
            None,
        )
    }

    /// Publish on behalf of an authenticated peer identity.
    ///
    /// When `identity` is bound (per-peer token), the entry's
    /// `author`/`node_id` are forced to the bound values; an
    /// explicit author that disagrees is rejected. A caller-supplied
    /// `author` therefore cannot spoof another teammate through
    /// this path.
    pub fn publish_local_as(
        &self,
        title: &str,
        topic: &str,
        body: &str,
        tags: Vec<String>,
        explicit_author: Option<&str>,
        identity: Option<&PeerIdentity>,
    ) -> Result<TeamKnowledgeEntry> {
        self.publish_inner(
            title,
            topic,
            body,
            tags,
            explicit_author,
            TeamKnowledgeStatus::Active,
            None,
            None,
            identity,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn publish_inner(
        &self,
        title: &str,
        topic: &str,
        body: &str,
        tags: Vec<String>,
        explicit_author: Option<&str>,
        status: TeamKnowledgeStatus,
        verified_at_unix: Option<i64>,
        superseded_by: Option<String>,
        identity: Option<&PeerIdentity>,
    ) -> Result<TeamKnowledgeEntry> {
        let title = title.trim();
        let body = body.trim();
        if title.is_empty() || body.is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "team knowledge requires non-empty `title` and `body`".into(),
            ));
        }
        if let Some(reason) = scan_for_secrets(title).or_else(|| scan_for_secrets(body)) {
            return Err(PrimeCortexError::InvalidInput(format!(
                "blocked team share: {reason} — remove credentials or use ${{ENV_VAR}} placeholders before sharing"
            )));
        }
        let topic = if topic.trim().is_empty() {
            "general"
        } else {
            topic.trim()
        };
        let cfg = self.cfg.lock().map(|g| g.clone()).unwrap_or_default();
        let bound = identity.filter(|i| i.is_bound());
        let author = if let Some(b) = bound {
            let bound_author = b.author.clone().unwrap_or_else(|| cfg.author.clone());
            if let Some(explicit) = explicit_author.map(str::trim).filter(|s| !s.is_empty())
                && explicit != bound_author
            {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "explicit author '{explicit}' does not match the authenticated peer identity '{bound_author}'"
                )));
            }
            bound_author
        } else {
            explicit_author
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&cfg.author)
                .to_owned()
        };
        let node_id = bound
            .and_then(|b| b.node_id.clone())
            .unwrap_or_else(|| cfg.node_id.clone());
        let slug = slugify(title);
        let id = format!("{topic}/{slug}");
        let path = format!("notes/team/{topic}/{slug}.md");
        let now = chrono::Utc::now().timestamp();
        let mut entry = TeamKnowledgeEntry {
            id: id.clone(),
            path,
            title: title.to_owned(),
            topic: topic.to_owned(),
            body: body.to_owned(),
            tags,
            author,
            node_id,
            updated_at_unix: now,
            sha256: String::new(),
            status,
            verified_at_unix,
            superseded_by,
        };
        entry.sha256 = compute_entry_hash(&entry);
        self.ingest_entries_as(std::slice::from_ref(&entry), identity)?;
        Ok(entry)
    }

    /// Update lifecycle status (`active` | `resolved` | `superseded`) of an existing entry.
    pub fn set_status(
        &self,
        id: &str,
        status: TeamKnowledgeStatus,
        superseded_by: Option<String>,
    ) -> Result<TeamKnowledgeEntry> {
        let updated = {
            let mut map = self
                .entries
                .lock()
                .map_err(|_| PrimeCortexError::Storage("team entries lock poisoned".into()))?;
            let entry = map.get_mut(id).ok_or_else(|| {
                PrimeCortexError::InvalidInput(format!("team entry '{id}' not found"))
            })?;
            entry.status = status;
            entry.superseded_by = superseded_by.filter(|s| !s.trim().is_empty());
            entry.updated_at_unix = chrono::Utc::now()
                .timestamp()
                .max(entry.updated_at_unix + 1);
            let recomputed = compute_entry_hash(entry);
            entry.sha256 = recomputed;
            let clone = entry.clone();
            self.save_entries_locked(&map)?;
            clone
        };
        Ok(updated)
    }

    /// Stamp `verified_at_unix` to the current time for an existing entry.
    pub fn verify_entry(&self, id: &str) -> Result<TeamKnowledgeEntry> {
        let mut map = self
            .entries
            .lock()
            .map_err(|_| PrimeCortexError::Storage("team entries lock poisoned".into()))?;
        let entry = map.get_mut(id).ok_or_else(|| {
            PrimeCortexError::InvalidInput(format!("team entry '{id}' not found"))
        })?;
        let now = chrono::Utc::now().timestamp();
        entry.verified_at_unix = Some(now);
        entry.updated_at_unix = now.max(entry.updated_at_unix + 1);
        let recomputed = compute_entry_hash(entry);
        entry.sha256 = recomputed;
        let clone = entry.clone();
        self.save_entries_locked(&map)?;
        Ok(clone)
    }

    /// Merge remote or local entries (Last-Write-Wins by `updated_at_unix`, deduplicated by `sha256`).
    /// Rejects any entry containing detected secrets before persisting or mirroring.
    /// Returns the newly accepted/updated entries so callers can trigger proactive notifications!
    ///
    /// This is the *local/trusted* ingest path (own `publish_local`
    /// output and in-process tests). Remote HTTP batches must go
    /// through [`ingest_entries_as`](Self::ingest_entries_as) with the
    /// identity authenticated from the presented bearer token.
    pub fn ingest_entries(
        &self,
        incoming: &[TeamKnowledgeEntry],
    ) -> Result<Vec<TeamKnowledgeEntry>> {
        self.ingest_entries_as(incoming, None)
    }

    /// Authenticated ingest: like [`ingest_entries`](Self::ingest_entries)
    /// plus, for every entry:
    /// - the `sha256` is recomputed (`compute_entry_hash`) and a
    ///   mismatch rejects the whole batch;
    /// - `updated_at_unix` (and `verified_at_unix`) are clamped to
    ///   `now + MAX_CLOCK_SKEW_SECS`, so a peer cannot win every
    ///   last-write-wins comparison with a far-future timestamp;
    /// - when `identity` is bound (per-peer token), the entry's
    ///   `author`/`node_id` must equal the bound identity.
    ///
    /// The whole batch is validated before anything is stored.
    pub fn ingest_entries_as(
        &self,
        incoming: &[TeamKnowledgeEntry],
        identity: Option<&PeerIdentity>,
    ) -> Result<Vec<TeamKnowledgeEntry>> {
        let now = chrono::Utc::now().timestamp();
        let ceiling = now.saturating_add(MAX_CLOCK_SKEW_SECS);
        let mut sanitized: Vec<TeamKnowledgeEntry> = Vec::with_capacity(incoming.len());
        for item in incoming {
            if let Some(reason) =
                scan_for_secrets(&item.title).or_else(|| scan_for_secrets(&item.body))
            {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "blocked team knowledge entry '{}': {reason}",
                    item.id
                )));
            }
            let expected = compute_entry_hash(item);
            if !tokens_match(&item.sha256, &expected) {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "team knowledge entry '{}': sha256 mismatch (recomputed {expected}, claimed {})",
                    item.id, item.sha256
                )));
            }
            // Path/id binding: the mirrored vault path is confined
            // to `notes/team/<id>.md` and the id is `<topic>/<slug>`,
            // so a peer cannot replay an entry onto `MEMORY.md` or
            // any other vault location.
            let expected_path = format!("notes/team/{}.md", item.id);
            let slug_ok = item
                .id
                .strip_prefix(&format!("{}/", item.topic))
                .is_some_and(|slug| !slug.is_empty() && !slug.contains('/'));
            if item.path != expected_path
                || !slug_ok
                || crate::vcs::validate_tree_path(&item.path).is_err()
            {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "team knowledge entry '{}': path {:?} must be {expected_path:?} (notes/team/**) with id '<topic>/<slug>'",
                    item.id, item.path
                )));
            }
            if let Some(bound) = identity.filter(|i| i.is_bound()) {
                let author_ok = bound.author.as_deref().is_none_or(|a| a == item.author);
                let node_ok = bound.node_id.as_deref().is_none_or(|n| n == item.node_id);
                if !author_ok || !node_ok {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "team knowledge entry '{}': author/node_id do not match the authenticated peer identity",
                        item.id
                    )));
                }
            }
            let mut clean = item.clone();
            clean.updated_at_unix = clean.updated_at_unix.min(ceiling);
            if let Some(v) = clean.verified_at_unix {
                clean.verified_at_unix = Some(v.min(ceiling));
            }
            sanitized.push(clean);
        }
        let incoming: &[TeamKnowledgeEntry] = &sanitized;
        let should_take = |prev: Option<&TeamKnowledgeEntry>, item: &TeamKnowledgeEntry| match prev
        {
            None => true,
            Some(prev) => {
                item.updated_at_unix > prev.updated_at_unix
                    || (item.updated_at_unix == prev.updated_at_unix && item.sha256 != prev.sha256)
            }
        };
        // Winners against the current map (re-checked at persist time).
        let mut accepted = Vec::new();
        {
            let map = self
                .entries
                .lock()
                .map_err(|_| PrimeCortexError::Storage("team entries lock poisoned".into()))?;
            for item in incoming {
                if should_take(map.get(&item.id), item) {
                    accepted.push(item.clone());
                }
            }
        }
        // Mirror into the local vault *before* persisting the team
        // store: a mirror failure (poisoned lock, disk error) aborts
        // the ingest with an error instead of recording the entry
        // as accepted/synced while vault search can never find it.
        // Mirroring is idempotent, so a retry after failure is safe.
        if !accepted.is_empty()
            && let Some(ref vault) = self.vault
        {
            for item in &accepted {
                let mut full_tags = item.tags.clone();
                if !full_tags.iter().any(|t| t == "team") {
                    full_tags.push("team".to_owned());
                }
                let annotated_body = format!(
                    "# {}\n_Team-Update von {} ({})_\n\n{}\n",
                    item.title, item.author, item.node_id, item.body
                );
                vault.put_and_commit(
                    &item.path,
                    &item.title,
                    &item.topic,
                    &annotated_body,
                    full_tags,
                    &format!("team-sync: {}", item.title),
                )?;
            }
        }
        let mut stored = Vec::new();
        {
            let mut map = self
                .entries
                .lock()
                .map_err(|_| PrimeCortexError::Storage("team entries lock poisoned".into()))?;
            for item in &accepted {
                if should_take(map.get(&item.id), item) {
                    map.insert(item.id.clone(), item.clone());
                    stored.push(item.clone());
                }
            }
            if !stored.is_empty() {
                self.save_entries_locked(&map)?;
            }
        }
        Ok(stored)
    }

    /// List team entries updated strictly after `since_unix` (newest first, capped to `limit`).
    #[must_use]
    pub fn list_since(&self, since_unix: i64, limit: usize) -> Vec<TeamKnowledgeEntry> {
        let mut items: Vec<TeamKnowledgeEntry> = self
            .entries
            .lock()
            .map(|g| {
                g.values()
                    .filter(|e| e.updated_at_unix > since_unix)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        items.sort_by_key(|a| std::cmp::Reverse(a.updated_at_unix));
        items.truncate(limit.clamp(1, 500));
        items
    }

    /// One oldest-first page of entries after the `(since_unix, after_id)`
    /// cursor, ordered by `(updated_at_unix, id)`. Sync pulls page
    /// through this cursor so more than one page of changes is never
    /// skipped by a cap (unlike the newest-first `list_since`).
    #[must_use]
    pub fn list_since_cursor(
        &self,
        since_unix: i64,
        after_id: Option<&str>,
        limit: usize,
    ) -> Vec<TeamKnowledgeEntry> {
        let after = after_id.unwrap_or("");
        let mut items: Vec<TeamKnowledgeEntry> = self
            .entries
            .lock()
            .map(|g| {
                g.values()
                    .filter(|e| {
                        e.updated_at_unix > since_unix
                            || (e.updated_at_unix == since_unix && e.id.as_str() > after)
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        items.sort_by(|a, b| {
            a.updated_at_unix
                .cmp(&b.updated_at_unix)
                .then_with(|| a.id.cmp(&b.id))
        });
        items.truncate(limit.clamp(1, 500));
        items
    }

    /// Search team entries by keyword across title, topic, body, tags, and author.
    /// Excludes `Superseded` entries by default so outdated state is never presented as current.
    #[must_use]
    pub fn search(
        &self,
        query: &str,
        topic: Option<&str>,
        limit: usize,
    ) -> Vec<TeamKnowledgeEntry> {
        self.search_with_options(query, topic, limit, false)
    }

    /// Search team entries with optional inclusion of `Superseded` historical entries.
    #[must_use]
    pub fn search_with_options(
        &self,
        query: &str,
        topic: Option<&str>,
        limit: usize,
        include_superseded: bool,
    ) -> Vec<TeamKnowledgeEntry> {
        let tokens: Vec<String> = query
            .to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|s| s.len() >= 2)
            .map(ToOwned::to_owned)
            .collect();
        let mut scored: Vec<(usize, u8, TeamKnowledgeEntry)> = self
            .entries
            .lock()
            .map(|g| {
                g.values()
                    .filter(|e| include_superseded || e.status != TeamKnowledgeStatus::Superseded)
                    .filter(|e| topic.is_none_or(|t| e.topic.eq_ignore_ascii_case(t)))
                    .filter_map(|e| {
                        let status_rank = match e.status {
                            TeamKnowledgeStatus::Active => 2,
                            TeamKnowledgeStatus::Resolved => 1,
                            TeamKnowledgeStatus::Superseded => 0,
                        };
                        if tokens.is_empty() {
                            return Some((1, status_rank, e.clone()));
                        }
                        let hay = format!(
                            "{} {} {} {} {}",
                            e.title,
                            e.topic,
                            e.body,
                            e.author,
                            e.tags.join(" ")
                        )
                        .to_lowercase();
                        let hits = tokens.iter().filter(|t| hay.contains(t.as_str())).count();
                        if hits > 0 {
                            Some((hits, status_rank, e.clone()))
                        } else {
                            None
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| b.2.updated_at_unix.cmp(&a.2.updated_at_unix))
        });
        scored
            .into_iter()
            .take(limit.clamp(1, 50))
            .map(|(_, _, e)| e)
            .collect()
    }

    /// Perform bidirectional HTTP sync (push local entries + pull remote entries) against
    /// the configured Team Hub and/or Peers.
    pub async fn sync_with_peers(&self) -> TeamSyncReport {
        let cfg = self.cfg.lock().map(|g| g.clone()).unwrap_or_default();
        let mut targets: Vec<String> = Vec::new();
        if let Some(hub) = cfg.hub_url.clone() {
            targets.push(hub);
        }
        for p in &cfg.peers {
            if !targets.contains(p) {
                targets.push(p.clone());
            }
        }
        let mut report = TeamSyncReport::default();
        if targets.is_empty() {
            report.total_entries = self.entries.lock().map(|g| g.len()).unwrap_or(0);
            return report;
        }
        let client = match reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .user_agent("primecortex-team-sync/0.1")
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                report.errors.push(format!("http client: {e}"));
                return report;
            }
        };
        let local_all: Vec<TeamKnowledgeEntry> = self
            .entries
            .lock()
            .map(|g| g.values().cloned().collect())
            .unwrap_or_default();

        const PAGE_LIMIT: usize = 500;
        const MAX_PAGES: usize = 100;
        let mut all_targets_ok = true;
        for target in targets {
            let base = target.trim_end_matches('/').to_owned();
            // Per-target outbound credential: exact target entry
            // first, then the shared token. No credential configured
            // for this target fails closed locally (recorded error,
            // no unauthenticated traffic, no watermark advance).
            let Some(outbound) = select_outbound_token(&cfg, &base) else {
                report.errors.push(format!(
                    "sync {base}: no outbound credential configured for this target \
                     (set the shared token or a per-target token)"
                ));
                all_targets_ok = false;
                continue;
            };
            // Pull identity is derived from the credential actually
            // presented to this target. When bound per-peer
            // identities are configured locally but the presented
            // credential does not establish one, the pull fails
            // instead of silently ingesting unbound entries.
            let pull_identity = self.authenticate_token(Some(&outbound));
            if !cfg.peer_tokens.is_empty()
                && !cfg.target_tokens.is_empty()
                && pull_identity.is_none()
            {
                report.errors.push(format!(
                    "pull {base}: outbound credential does not establish a bound peer identity; \
                     refusing unbound pull"
                ));
                all_targets_ok = false;
                continue;
            }

            // 1. Push local knowledge batch (failure is recorded
            // but no longer skips the pull for this target).
            let mut push_ok = true;
            let push_req = client
                .post(format!("{base}/api/team/knowledge"))
                .bearer_auth(&outbound)
                .json(&serde_json::json!({ "entries": local_all }));
            match push_req.send().await {
                Ok(resp) if resp.status().is_success() => {
                    if let Ok(v) = resp.json::<serde_json::Value>().await {
                        report.pushed +=
                            usize::try_from(v["accepted"].as_u64().unwrap_or(0)).unwrap_or(0);
                    }
                }
                Ok(resp) => {
                    push_ok = false;
                    report
                        .errors
                        .push(format!("push {base}: HTTP {}", resp.status()));
                }
                Err(e) => {
                    push_ok = false;
                    report.errors.push(format!("push {base}: {e}"));
                }
            }

            // 2. Pull remote knowledge in cursor pages. Any parse
            // or ingest failure is a per-target error: the target
            // is not marked synced and the watermark does not
            // advance past the failed page, so it is retried.
            let mut pull_ok = true;
            let mut cursor_ts = cfg.last_sync_unix;
            let mut cursor_id = String::new();
            for _page in 0..MAX_PAGES {
                let url = format!(
                    "{base}/api/team/knowledge?since={cursor_ts}&after={cursor_id}&limit={PAGE_LIMIT}"
                );
                let pull_req = client.get(&url).bearer_auth(&outbound);
                let page = match pull_req.send().await {
                    Ok(resp) if resp.status().is_success() => {
                        match resp.json::<serde_json::Value>().await {
                            Ok(v) => match serde_json::from_value::<Vec<TeamKnowledgeEntry>>(
                                v["entries"].clone(),
                            ) {
                                Ok(remote) => remote,
                                Err(e) => {
                                    pull_ok = false;
                                    report
                                        .errors
                                        .push(format!("pull {base}: invalid entries JSON: {e}"));
                                    break;
                                }
                            },
                            Err(e) => {
                                pull_ok = false;
                                report
                                    .errors
                                    .push(format!("pull {base}: invalid JSON: {e}"));
                                break;
                            }
                        }
                    }
                    Ok(resp) => {
                        pull_ok = false;
                        report
                            .errors
                            .push(format!("pull {base}: HTTP {}", resp.status()));
                        break;
                    }
                    Err(e) => {
                        pull_ok = false;
                        report.errors.push(format!("pull {base}: {e}"));
                        break;
                    }
                };
                if page.is_empty() {
                    break;
                }
                let page_len = page.len();
                let mut next_cursor = (cursor_ts, cursor_id.clone());
                for e in &page {
                    if (e.updated_at_unix, e.id.as_str()) > (next_cursor.0, next_cursor.1.as_str())
                    {
                        next_cursor = (e.updated_at_unix, e.id.clone());
                    }
                }
                match self.ingest_entries_as(&page, pull_identity.as_ref()) {
                    Ok(accepted) => {
                        report.pulled += accepted.len();
                    }
                    Err(e) => {
                        pull_ok = false;
                        report
                            .errors
                            .push(format!("pull {base}: ingest rejected: {e}"));
                        break;
                    }
                }
                cursor_ts = next_cursor.0;
                cursor_id = next_cursor.1;
                if page_len < PAGE_LIMIT {
                    break;
                }
                if _page + 1 >= MAX_PAGES {
                    pull_ok = false;
                    report.errors.push(format!(
                        "pull {base}: exceeded {MAX_PAGES} pages; watermark not advanced"
                    ));
                }
            }
            if push_ok && pull_ok {
                report.synced_targets.push(base.clone());
            } else {
                all_targets_ok = false;
            }
        }
        // Advance the watermark only when every target fully
        // succeeded: a failed/partial pull is retried from the old
        // cursor next round (dedup makes re-ingest safe).
        if all_targets_ok
            && !report.synced_targets.is_empty()
            && let Ok(mut g) = self.cfg.lock()
        {
            g.last_sync_unix = chrono::Utc::now().timestamp();
            if let Err(e) = self.save_cfg_locked(&g) {
                report.errors.push(format!("save sync watermark: {e}"));
            }
        }
        report.total_entries = self.entries.lock().map(|g| g.len()).unwrap_or(0);
        report
    }

    /// Register `team.share`, `team.recall`, and `team.sync` agent tools into `registry`.
    pub fn register_tools(&self, registry: &mut ToolRegistry) {
        registry.register(Arc::new(TeamShareTool {
            store: self.clone(),
        }));
        registry.register(Arc::new(TeamRecallTool {
            store: self.clone(),
        }));
        registry.register(Arc::new(TeamSyncTool {
            store: self.clone(),
        }));
    }

    fn save_cfg_locked(&self, cfg: &TeamSyncConfig) -> Result<()> {
        let p = self.data_dir.join("team-sync.json");
        let tmp = self
            .data_dir
            .join(format!("team-sync.json.tmp.{}", std::process::id()));
        let body = serde_json::to_string_pretty(cfg)
            .map_err(|e| PrimeCortexError::Storage(format!("serialize team cfg: {e}")))?;
        write_private(&tmp, body.as_bytes())?;
        std::fs::rename(&tmp, &p)
            .map_err(|e| PrimeCortexError::Storage(format!("rename team cfg: {e}")))?;
        Ok(())
    }

    fn save_entries_locked(&self, map: &BTreeMap<String, TeamKnowledgeEntry>) -> Result<()> {
        let p = self.data_dir.join("team-knowledge.json");
        let tmp = self
            .data_dir
            .join(format!("team-knowledge.json.tmp.{}", std::process::id()));
        let list: Vec<&TeamKnowledgeEntry> = map.values().collect();
        let body = serde_json::to_string_pretty(&list)
            .map_err(|e| PrimeCortexError::Storage(format!("serialize team knowledge: {e}")))?;
        std::fs::write(&tmp, body)
            .map_err(|e| PrimeCortexError::Storage(format!("write team knowledge: {e}")))?;
        std::fs::rename(&tmp, &p)
            .map_err(|e| PrimeCortexError::Storage(format!("rename team knowledge: {e}")))?;
        Ok(())
    }
}

/// Agent tool `team.share`: publish an operational change, incident note, or learned solution to the team.
pub struct TeamShareTool {
    store: TeamSyncStore,
}

#[async_trait]
impl Tool for TeamShareTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "team.share".to_owned(),
            description: "Share an infrastructure change (e.g. switch/VLAN/firewall/server edit), \
                runbook, or learned solution into the shared Team Knowledge Base so every teammate's \
                PrimeCortex agent immediately knows about it."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "title": { "type": "string", "description": "Short descriptive title (e.g. 'Core-Switch SW-01 Port 12 -> VLAN 40')." },
                    "topic": { "type": "string", "description": "Category (e.g. 'network', 'infra', 'incident', 'runbook', 'code')." },
                    "body": { "type": "string", "description": "Full details, exact changes, rollback notes, and impact." },
                    "tags": { "type": "array", "items": { "type": "string" } }
                },
                "required": ["title", "body"]
            }),
            mutates: true,
            requires_approval: true,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let title = arguments
            .get("title")
            .and_then(|v| v.as_str())
            .ok_or_else(|| PrimeCortexError::InvalidInput("team.share requires `title`".into()))?;
        let body = arguments
            .get("body")
            .and_then(|v| v.as_str())
            .ok_or_else(|| PrimeCortexError::InvalidInput("team.share requires `body`".into()))?;
        let topic = arguments
            .get("topic")
            .and_then(|v| v.as_str())
            .unwrap_or("infra");
        let tags: Vec<String> = arguments
            .get("tags")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(ToOwned::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let entry = self.store.publish_local(title, topic, body, tags, None)?;
        let sync_report = self.store.sync_with_peers().await;
        Ok(ToolOutput::ok(serde_json::json!({
            "shared": entry,
            "sync": sync_report,
        })))
    }
}

/// Agent tool `team.recall`: search the shared Team Knowledge Base for teammate changes & runbooks.
pub struct TeamRecallTool {
    store: TeamSyncStore,
}

#[async_trait]
impl Tool for TeamRecallTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "team.recall".to_owned(),
            description: "Search the shared Team Knowledge Base for infrastructure changes, \
                switch/server updates, incident reports, and solutions recorded by teammates."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search keywords (e.g. 'SW-01 VLAN', 'proxmox backup')." },
                    "topic": { "type": "string", "description": "Optional category filter." },
                    "limit": { "type": "integer", "description": "Max results (default 10)." },
                    "include_superseded": { "type": "boolean", "description": "Include historical superseded entries (default false)." }
                },
                "required": ["query"]
            }),
            mutates: false,
            requires_approval: false,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let query = arguments
            .get("query")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let topic = arguments.get("topic").and_then(|v| v.as_str());
        let limit = arguments
            .get("limit")
            .and_then(|v| v.as_u64())
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(10);
        let include_superseded = arguments
            .get("include_superseded")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        // Pure local read: recall never syncs. Network sync is the
        // explicit, approval-gated `team.sync` tool (and the
        // approved `team.share` egress), so a read-only recall
        // cannot silently push the whole corpus to peers.
        let hits = self
            .store
            .search_with_options(query, topic, limit, include_superseded);
        let annotated: Vec<serde_json::Value> = hits
            .iter()
            .map(|e| {
                let mut v = serde_json::to_value(e).unwrap_or_default();
                let note = match e.status {
                    TeamKnowledgeStatus::Active => "current active state",
                    TeamKnowledgeStatus::Resolved => {
                        "HISTORICAL RESOLVED INCIDENT (previously solved issue, not active state)"
                    }
                    TeamKnowledgeStatus::Superseded => {
                        "SUPERSEDED (outdated — do not treat as current state)"
                    }
                };
                v["lifecycle_note"] = serde_json::json!(note);
                v
            })
            .collect();
        Ok(ToolOutput::ok(serde_json::json!({
            "count": annotated.len(),
            "entries": annotated,
        })))
    }
}

/// Agent tool `team.sync`: explicitly push local entries to and
/// pull remote entries from the configured hub/peers. This is the
/// only recall-adjacent egress besides approved `team.share`, so
/// it is approval-gated and marked mutating.
pub struct TeamSyncTool {
    store: TeamSyncStore,
}

#[async_trait]
impl Tool for TeamSyncTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "team.sync".to_owned(),
            description: "Synchronize the local Team Knowledge Base with the configured \
                hub/peers: push local entries and pull remote updates. \
                Approval-gated because it sends local entries to other nodes."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            mutates: true,
            requires_approval: true,
        }
    }

    async fn run(&self, _ctx: &ToolContext, _arguments: serde_json::Value) -> Result<ToolOutput> {
        let report = self.store.sync_with_peers().await;
        Ok(ToolOutput::ok(serde_json::json!({ "report": report })))
    }
}

/// Load a JSON file, distinguishing "missing" (fresh default) from
/// "corrupt": a parse error (or empty file from a torn write)
/// preserves the original bytes under `<name>.corrupt-<ts>` and
/// returns an error, so a later save can never silently overwrite
/// the only copy of the data with defaults.
fn load_json_or_default<T: serde::de::DeserializeOwned>(path: &Path, default: T) -> Result<T> {
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(default),
        Err(e) => {
            return Err(PrimeCortexError::Storage(format!(
                "read {}: {e}",
                path.display()
            )));
        }
    };
    if raw.trim().is_empty() {
        let preserved = preserve_corrupt(path);
        return Err(PrimeCortexError::Storage(format!(
            "corrupt JSON in {} (empty file; preserved at {})",
            path.display(),
            preserved.display()
        )));
    }
    serde_json::from_str(&raw).map_err(|e| {
        let preserved = preserve_corrupt(path);
        PrimeCortexError::Storage(format!(
            "corrupt JSON in {} (preserved at {}): {e}",
            path.display(),
            preserved.display()
        ))
    })
}

/// Rename `path` aside to `<filename>.corrupt-<unix-ts>` and return
/// the new path (or `path` itself if the rename failed).
fn preserve_corrupt(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("data.json");
    let ts = chrono::Utc::now().timestamp();
    let aside = path.with_file_name(format!("{name}.corrupt-{ts}"));
    if std::fs::rename(path, &aside).is_ok() {
        aside
    } else {
        path.to_path_buf()
    }
}

fn slugify(s: &str) -> String {
    let out: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .chars()
        .take(48)
        .collect();
    if out.is_empty() {
        "note".to_owned()
    } else {
        out
    }
}

fn sha256_hex(s: &str) -> String {
    let mut h = Sha256::new();
    h.update(s.as_bytes());
    format!("{:x}", h.finalize())
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(path)
            .map_err(|e| PrimeCortexError::Storage(format!("write {}: {e}", path.display())))?;
        f.write_all(bytes)
            .map_err(|e| PrimeCortexError::Storage(format!("write {}: {e}", path.display())))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, bytes)
            .map_err(|e| PrimeCortexError::Storage(format!("write {}: {e}", path.display())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_teammates_sync_switch_change_into_shared_vault() {
        let base = std::env::temp_dir().join(format!("pc-team-sync-{}", std::process::id()));
        let dir_a = base.join("node-a");
        let dir_b = base.join("node-b");
        let _ = std::fs::remove_dir_all(&base);

        let vault_a = SharedVault::open(dir_a.join("vault"), "alice").expect("va");
        let vault_b = SharedVault::open(dir_b.join("vault"), "bob").expect("vb");
        let store_a = TeamSyncStore::open(&dir_a, Some(vault_a)).expect("sa");
        let store_b = TeamSyncStore::open(&dir_b, Some(vault_b.clone())).expect("sb");

        store_a
            .update_config(
                Some("alice".into()),
                Some("container-a".into()),
                None,
                None,
                None,
                None,
            )
            .expect("cfg a");
        let entry = store_a
            .publish_local(
                "Core-Switch SW-01 Port 12 VLAN Change",
                "network",
                "Port 12 moved from VLAN 10 to VLAN 40 (Mgmt). Trunk verified.",
                vec!["switch".into(), "vlan40".into()],
                None,
            )
            .expect("publish");

        // Simulate Bob pulling Alice's team feed.
        let batch = store_a.list_since(0, 20);
        assert_eq!(batch.len(), 1);
        let accepted = store_b.ingest_entries(&batch).expect("ingest");
        assert_eq!(accepted.len(), 1);
        assert_eq!(accepted[0].id, entry.id);

        // Bob's agent immediately finds Alice's switch change via team.recall AND vault BM25!
        let hits = store_b.search("SW-01 VLAN 40", Some("network"), 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].author, "alice");
        let vhits = vault_b.search("SW-01 VLAN 40", None, 5);
        assert!(!vhits.is_empty(), "mirrored into local vault BM25");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn secret_blocker_rejects_keys_tokens_jwts_and_passwords_but_allows_placeholders() {
        let dir = std::env::temp_dir().join(format!("pc-team-sec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = TeamSyncStore::open(&dir, None).expect("open");

        let bad_cases = [
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA\n-----END RSA PRIVATE KEY-----",
            "Use key sk-proj-abcdefghijklmnopqrstuvwxyz123456 for prod",
            "GitHub token ghp_1234567890abcdefghijklmnop",
            "AWS key AKIAIOSFODNN7EXAMPLE999",
            "Authorization: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
            "db_password = SuperSecretProdPassword99!",
        ];
        for sample in bad_cases {
            assert!(
                scan_for_secrets(sample).is_some(),
                "expected secret scan to block: {sample}"
            );
            let err = store
                .publish_local("Bad Note", "infra", sample, vec![], None)
                .unwrap_err();
            assert!(
                err.to_string().contains("blocked team share"),
                "unexpected error: {err}"
            );
        }

        // Safe placeholders & normal infra notes MUST pass!
        let ok = store.publish_local(
            "Safe Runbook",
            "infra",
            "Set api_key = ${PROD_API_KEY} and Authorization: Bearer ${TOKEN_VAR}. Switch SW-01 VLAN 40.",
            vec!["runbook".into()],
            None,
        );
        assert!(ok.is_ok(), "safe placeholder note should pass: {ok:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn team_sync_token_verification_dedup_lww_and_status_lifecycle() {
        let dir = std::env::temp_dir().join(format!("pc-team-life-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = TeamSyncStore::open(&dir, None).expect("open");

        // Token check: fail-closed when unset (sync disabled), enforced when configured
        assert!(!store.verify_token(None));
        assert!(!store.verify_token(Some("anything")));
        assert!(!store.sync_configured());
        store
            .update_config(
                None,
                None,
                None,
                None,
                Some("shared-team-tok-99".into()),
                None,
            )
            .expect("set tok");
        assert!(!store.verify_token(None));
        assert!(!store.verify_token(Some("wrong")));
        assert!(store.verify_token(Some("shared-team-tok-99")));

        // Lifecycle: Active, Resolved, Superseded
        let old = store
            .publish_local(
                "Switch SW-01 VLAN 10",
                "network",
                "Legacy VLAN 10 config",
                vec![],
                None,
            )
            .expect("old");
        let cur = store
            .publish_local(
                "Switch SW-01 VLAN 40",
                "network",
                "Current VLAN 40 config",
                vec![],
                None,
            )
            .expect("cur");
        let inc = store
            .publish_local_with_meta(
                "Switch SW-01 Link Flap",
                "incident",
                "SFP module replaced, SW-01 link stable again.",
                vec!["incident".into()],
                None,
                TeamKnowledgeStatus::Resolved,
                None,
                None,
            )
            .expect("inc");

        // Mark old as superseded by cur, verify cur
        let sup = store
            .set_status(
                &old.id,
                TeamKnowledgeStatus::Superseded,
                Some(cur.id.clone()),
            )
            .expect("supersede");
        assert_eq!(sup.status, TeamKnowledgeStatus::Superseded);
        assert_eq!(sup.superseded_by.as_deref(), Some(cur.id.as_str()));

        let ver = store.verify_entry(&cur.id).expect("verify");
        assert!(ver.verified_at_unix.is_some());

        // Default recall excludes Superseded, ranks Active above Resolved!
        let default_hits = store.search("SW-01", None, 10);
        assert_eq!(default_hits.len(), 2);
        assert_eq!(default_hits[0].id, cur.id);
        assert_eq!(default_hits[0].status, TeamKnowledgeStatus::Active);
        assert_eq!(default_hits[1].id, inc.id);
        assert_eq!(default_hits[1].status, TeamKnowledgeStatus::Resolved);

        // Opt-in `include_superseded` returns all 3
        let all_hits = store.search_with_options("SW-01", None, 10, true);
        assert_eq!(all_hits.len(), 3);

        // LWW conflict & dedup: identical entry ignored, older timestamp ignored, newer wins
        let dup = store
            .ingest_entries(std::slice::from_ref(&ver))
            .expect("dup");
        assert!(dup.is_empty());
        let mut stale = ver.clone();
        stale.updated_at_unix -= 100;
        stale.body = "Stale overwrite".into();
        stale.sha256 = compute_entry_hash(&stale);
        assert!(store.ingest_entries(&[stale]).expect("stale").is_empty());
        let mut newer = ver;
        newer.updated_at_unix += 50;
        newer.body = "Verified VLAN 40 trunk".into();
        newer.sha256 = compute_entry_hash(&newer);
        assert_eq!(store.ingest_entries(&[newer]).expect("newer").len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ingest_rejects_hash_mismatch_and_clamps_future_timestamps() {
        let dir = std::env::temp_dir().join(format!("pc-team-hash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = TeamSyncStore::open(&dir, None).expect("open");
        let entry = store
            .publish_local("Hash Guard Note", "infra", "body one", vec![], None)
            .expect("publish");

        // Tampered body with the original hash: rejected, nothing stored.
        let mut tampered = entry.clone();
        tampered.body = "body rewritten by attacker".into();
        tampered.updated_at_unix += 10_000;
        let err = store
            .ingest_entries(&[tampered])
            .expect_err("hash mismatch");
        assert!(err.to_string().contains("sha256 mismatch"), "{err}");

        // Far-future timestamp with a *correct* hash: clamped to now+300.
        let mut future = entry.clone();
        future.body = "body two".into();
        future.updated_at_unix = chrono::Utc::now().timestamp() + 1_000_000;
        future.sha256 = compute_entry_hash(&future);
        let accepted = store.ingest_entries(&[future]).expect("clamped ingest");
        assert_eq!(accepted.len(), 1);
        let ceiling = chrono::Utc::now().timestamp() + MAX_CLOCK_SKEW_SECS;
        assert!(
            accepted[0].updated_at_unix <= ceiling,
            "updated_at {} must be clamped to <= {ceiling}",
            accepted[0].updated_at_unix
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn per_peer_token_binds_author_and_node_on_ingest() {
        let dir = std::env::temp_dir().join(format!("pc-team-peer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = TeamSyncStore::open(&dir, None).expect("open");
        store
            .update_peer_tokens(vec![PeerToken {
                token: "alice-peer-token".into(),
                author: "alice".into(),
                node_id: "node-a".into(),
            }])
            .expect("peer tokens");
        assert!(store.sync_configured());
        assert!(store.verify_token(Some("alice-peer-token")));
        let identity = store
            .authenticate_token(Some("alice-peer-token"))
            .expect("bound identity");
        assert!(identity.is_bound());

        // Entry claiming alice/node-a passes under alice's token.
        let mut good = store
            .publish_local("Peer Note", "infra", "signed body", vec![], Some("alice"))
            .expect("publish alice");
        good.node_id = "node-a".into();
        good.updated_at_unix += 1;
        good.sha256 = compute_entry_hash(&good);
        assert_eq!(
            store
                .ingest_entries_as(&[good.clone()], Some(&identity))
                .expect("bound ingest")
                .len(),
            1
        );

        // Same token, spoofed author: rejected.
        let mut spoof = good.clone();
        spoof.author = "mallory".into();
        spoof.updated_at_unix += 5;
        spoof.sha256 = compute_entry_hash(&spoof);
        let err = store
            .ingest_entries_as(&[spoof], Some(&identity))
            .expect_err("spoofed author must be rejected");
        assert!(err.to_string().contains("identity"), "{err}");

        // Shared token stays one unbound identity (no author binding).
        store
            .update_config(None, None, None, None, Some("shared-tok".into()), None)
            .expect("shared token");
        let shared = store
            .authenticate_token(Some("shared-tok"))
            .expect("shared identity");
        assert!(!shared.is_bound());
        let mut any_author = good.clone();
        any_author.author = "carol".into();
        any_author.updated_at_unix += 10;
        any_author.sha256 = compute_entry_hash(&any_author);
        assert_eq!(
            store
                .ingest_entries_as(&[any_author], Some(&shared))
                .expect("shared ingest")
                .len(),
            1
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ext9_scanner_catches_json_basic_bearer_masking_and_credential_urls() {
        let bad: Vec<String> = vec![
            r#"{"api_key": "synthetic-value-123456"}"#.to_owned(),
            r#"{"password": "synthetic-value-123456"}"#.to_owned(),
            "Authorization: Basic c3ludGhldGljLXBhc3N3b3JkLTEyMzQ1Njc4OTA=".to_owned(),
            "Bearer *** then Bearer syntheticlongtoken1234567890".to_owned(),
            "postgres://svcuser:syntheticpass@db.example.com/app".to_owned(),
            format!(
                "DATABASE_URL=postgres://svcuser:{}@db.example.com/app",
                "syntheticpass"
            ),
            format!("database_url = {}-value-123456", "synthetic"),
        ];
        for sample in &bad {
            assert!(
                scan_for_secrets(sample).is_some(),
                "scanner must block: {sample}"
            );
        }
        let ok_cases = [
            r#"{"api_key": "${API_KEY}"}"#,
            "Authorization: Bearer ${TOKEN}",
            "see https://user@example.com/docs for details",
            "Basic authentication is documented elsewhere",
        ];
        for sample in ok_cases {
            assert!(
                scan_for_secrets(sample).is_none(),
                "scanner must allow placeholder/non-secret: {sample} -> {:?}",
                scan_for_secrets(sample)
            );
        }
    }

    #[test]
    fn ext3_hash_covers_all_entry_fields_and_path_is_confined() {
        let dir = std::env::temp_dir().join(format!("pc-team-ext3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = TeamSyncStore::open(&dir, None).expect("open");
        let entry = store
            .publish_local(
                "Hash Cover Note",
                "infra",
                "body one",
                vec!["a".into()],
                None,
            )
            .expect("publish");
        let now = chrono::Utc::now().timestamp();
        let mut tampers: Vec<(&str, TeamKnowledgeEntry)> = Vec::new();
        let mut t = entry.clone();
        t.id = "infra/other-note".into();
        t.updated_at_unix += 1;
        tampers.push(("id", t));
        let mut t = entry.clone();
        t.path = "MEMORY.md".into();
        t.updated_at_unix += 1;
        tampers.push(("path", t));
        let mut t = entry.clone();
        t.node_id = "node-other".into();
        t.updated_at_unix += 1;
        tampers.push(("node_id", t));
        let mut t = entry.clone();
        t.tags = vec!["forged".into()];
        t.updated_at_unix += 1;
        tampers.push(("tags", t));
        let mut t = entry.clone();
        t.verified_at_unix = Some(now);
        t.updated_at_unix += 1;
        tampers.push(("verified_at_unix", t));
        let mut t = entry.clone();
        t.superseded_by = Some("infra/whatever".into());
        t.updated_at_unix += 1;
        tampers.push(("superseded_by", t));
        let mut t = entry.clone();
        t.updated_at_unix += 10_000;
        tampers.push(("updated_at_unix", t));
        for (field, tampered) in tampers {
            let err = store
                .ingest_entries(&[tampered])
                .expect_err(&format!("tampered {field} must be rejected"));
            assert!(
                err.to_string().contains("sha256 mismatch"),
                "{field}: {err}"
            );
        }
        // Even with a recomputed hash, a path outside notes/team/** and
        // an id/path mismatch must be rejected.
        let mut evil = entry.clone();
        evil.path = "MEMORY.md".into();
        evil.updated_at_unix += 5;
        evil.sha256 = compute_entry_hash(&evil);
        assert!(
            store.ingest_entries(&[evil]).is_err(),
            "mirrored path outside notes/team/** must be rejected"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Minimal fake team hub on loopback for sync tests.
    struct FakeHub {
        base: String,
        requests: Arc<Mutex<Vec<String>>>,
    }

    fn hub_entry(idx: usize, updated: i64) -> TeamKnowledgeEntry {
        let id = format!("infra/entry-{idx:04}");
        let mut e = TeamKnowledgeEntry {
            id: id.clone(),
            path: format!("notes/team/{id}.md"),
            title: format!("Entry {idx}"),
            topic: "infra".into(),
            body: format!("body {idx}"),
            tags: vec![],
            author: "alice".into(),
            node_id: "node-a".into(),
            updated_at_unix: updated,
            sha256: String::new(),
            status: TeamKnowledgeStatus::Active,
            verified_at_unix: None,
            superseded_by: None,
        };
        e.sha256 = compute_entry_hash(&e);
        e
    }

    async fn start_fake_hub(
        entries: Vec<TeamKnowledgeEntry>,
        required_token: Option<String>,
        garbage_get: bool,
    ) -> FakeHub {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind hub");
        let addr = listener.local_addr().expect("addr");
        let requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let entries = Arc::new(Mutex::new(entries));
        let reqs = Arc::clone(&requests);
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let reqs = Arc::clone(&reqs);
                let entries = Arc::clone(&entries);
                let required = required_token.clone();
                tokio::spawn(async move {
                    let mut buf: Vec<u8> = Vec::new();
                    let mut chunk = [0u8; 8192];
                    loop {
                        match tokio::time::timeout(
                            std::time::Duration::from_millis(300),
                            sock.read(&mut chunk),
                        )
                        .await
                        {
                            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                            Ok(Ok(n)) => {
                                buf.extend_from_slice(&chunk[..n]);
                                if buf.windows(4).any(|w| w == b"\r\n\r\n") && body_complete(&buf) {
                                    break;
                                }
                            }
                        }
                    }
                    let text = String::from_utf8_lossy(&buf).into_owned();
                    let first = text.lines().next().unwrap_or("").to_owned();
                    reqs.lock().expect("reqs").push(first.clone());
                    let authed = match &required {
                        None => true,
                        Some(tok) => text
                            .to_ascii_lowercase()
                            .contains(&format!("authorization: bearer {tok}").to_ascii_lowercase()),
                    };
                    let (code, body): (&str, String) = if !authed {
                        ("401 Unauthorized", r#"{"error":"bad token"}"#.to_owned())
                    } else if first.starts_with("POST") {
                        ("200 OK", r#"{"accepted":0}"#.to_owned())
                    } else if first.starts_with("GET") && garbage_get {
                        ("200 OK", "this is not json".to_owned())
                    } else if first.starts_with("GET") {
                        let served = serve_get(&entries.lock().expect("entries"), &first);
                        ("200 OK", serde_json::json!({"entries": served}).to_string())
                    } else {
                        ("404 Not Found", "{}".to_owned())
                    };
                    let resp = format!(
                        "HTTP/1.1 {code}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        FakeHub {
            base: format!("http://{addr}"),
            requests,
        }
    }

    fn body_complete(buf: &[u8]) -> bool {
        let text = String::from_utf8_lossy(buf);
        let Some((head, body)) = text.split_once("\r\n\r\n") else {
            return false;
        };
        let len: usize = head
            .lines()
            .filter_map(|l| {
                l.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|v| v.trim().to_owned())
            })
            .filter_map(|v| v.parse().ok())
            .next()
            .unwrap_or(0);
        body.len() >= len
    }

    fn query_param(first: &str, key: &str) -> Option<String> {
        let query = first.split('?').nth(1)?;
        query
            .split('&')
            .filter_map(|pair| {
                let (k, v) = pair.split_once('=')?;
                (k == key).then(|| v.split_whitespace().next().unwrap_or("").to_owned())
            })
            .next()
    }

    fn serve_get(all: &[TeamKnowledgeEntry], first: &str) -> Vec<TeamKnowledgeEntry> {
        let since: i64 = query_param(first, "since")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        if let Some(limit_s) = query_param(first, "limit") {
            // Cursor mode (fixed client): oldest-first pages.
            let limit: usize = limit_s.parse().unwrap_or(100);
            let after = query_param(first, "after").unwrap_or_default();
            let mut v: Vec<TeamKnowledgeEntry> = all
                .iter()
                .filter(|e| {
                    e.updated_at_unix > since
                        || (e.updated_at_unix == since && e.id.as_str() > after.as_str())
                })
                .cloned()
                .collect();
            v.sort_by(|a, b| {
                a.updated_at_unix
                    .cmp(&b.updated_at_unix)
                    .then_with(|| a.id.cmp(&b.id))
            });
            v.truncate(limit.clamp(1, 500));
            v
        } else {
            // Legacy mode (current server): newest-first, default 100.
            let mut v: Vec<TeamKnowledgeEntry> = all
                .iter()
                .filter(|e| e.updated_at_unix > since)
                .cloned()
                .collect();
            v.sort_by_key(|e| std::cmp::Reverse(e.updated_at_unix));
            v.truncate(100);
            v
        }
    }

    fn ctx(dir: &Path) -> ToolContext {
        ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "test-session".into(),
        }
    }

    #[tokio::test]
    async fn ext2_recall_makes_no_network_calls_and_share_is_gated() {
        let hub = start_fake_hub(vec![], Some("shared-tok".into()), false).await;
        let dir = std::env::temp_dir().join(format!("pc-team-ext2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = TeamSyncStore::open(&dir, None).expect("open");
        store
            .update_config(
                Some("alice".into()),
                Some("node-a".into()),
                Some(hub.base.clone()),
                None,
                Some("shared-tok".into()),
                None,
            )
            .expect("cfg");
        let recall = TeamRecallTool {
            store: store.clone(),
        };
        let out = recall
            .run(&ctx(&dir), serde_json::json!({"query": "anything"}))
            .await
            .expect("recall");
        assert_eq!(out.content["count"], 0);
        assert!(
            hub.requests.lock().expect("reqs").is_empty(),
            "team.recall must be a pure local read, got: {:?}",
            hub.requests.lock().expect("reqs")
        );
        let share_def = TeamShareTool {
            store: store.clone(),
        }
        .definition();
        assert!(
            share_def.requires_approval,
            "team.share egress must be approval-gated"
        );
        assert!(share_def.mutates);
        let mut reg = ToolRegistry::new();
        store.register_tools(&mut reg);
        let sync_tool = reg.get("team.sync").expect("explicit team.sync tool");
        let sync_def = sync_tool.definition();
        assert!(sync_def.mutates && sync_def.requires_approval);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ext4_pull_failure_neither_marks_synced_nor_advances_watermark() {
        let mut poison = hub_entry(0, 1_000);
        poison.sha256 = "0".repeat(64);
        let hub = start_fake_hub(vec![poison], Some("shared-tok".into()), false).await;
        let dir = std::env::temp_dir().join(format!("pc-team-ext4f-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = TeamSyncStore::open(&dir, None).expect("open");
        store
            .update_config(
                None,
                None,
                Some(hub.base.clone()),
                None,
                Some("shared-tok".into()),
                None,
            )
            .expect("cfg");
        let report = store.sync_with_peers().await;
        assert!(
            !report.errors.is_empty(),
            "pull failure must be reported: {report:?}"
        );
        assert!(
            !report.synced_targets.contains(&hub.base),
            "a failed pull must not be marked synced: {report:?}"
        );
        assert_eq!(
            store.status().last_sync_unix,
            0,
            "watermark must not advance past failed entries"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ext4_sync_pages_through_all_entries() {
        let base_ts = chrono::Utc::now().timestamp() - 20_000;
        let entries: Vec<TeamKnowledgeEntry> =
            (0..505).map(|i| hub_entry(i, base_ts + i as i64)).collect();
        let hub = start_fake_hub(entries, Some("shared-tok".into()), false).await;
        let dir = std::env::temp_dir().join(format!("pc-team-ext4p-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = TeamSyncStore::open(&dir, None).expect("open");
        store
            .update_config(
                None,
                None,
                Some(hub.base.clone()),
                None,
                Some("shared-tok".into()),
                None,
            )
            .expect("cfg");
        let report = store.sync_with_peers().await;
        assert!(report.errors.is_empty(), "sync errors: {:?}", report.errors);
        assert_eq!(
            store.status().entry_count,
            505,
            "every entry must be pulled via paging, not just the newest page"
        );
        assert!(store.status().last_sync_unix > 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ext5_per_target_credential_syncs_without_shared_token() {
        let entry = hub_entry(0, chrono::Utc::now().timestamp() - 100);
        let hub = start_fake_hub(vec![entry], Some("target-tok".into()), false).await;
        let dir = std::env::temp_dir().join(format!("pc-team-ext5-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = TeamSyncStore::open(&dir, None).expect("open");
        store
            .update_config(None, None, Some(hub.base.clone()), None, None, None)
            .expect("cfg");
        store
            .update_target_tokens(vec![PeerTargetToken {
                url: hub.base.clone(),
                token: "target-tok".into(),
            }])
            .expect("target tokens");
        assert_eq!(
            store.outbound_token_for(&hub.base).as_deref(),
            Some("target-tok")
        );
        assert_eq!(
            store.outbound_token_for("http://127.0.0.1:1"),
            None,
            "unconfigured targets get no credential"
        );
        let report = store.sync_with_peers().await;
        assert!(report.errors.is_empty(), "errors: {:?}", report.errors);
        assert_eq!(report.pulled, 1);
        assert_eq!(store.status().entry_count, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ext5_unestablishable_bound_identity_fails_pull() {
        let entry = hub_entry(0, chrono::Utc::now().timestamp() - 100);
        let hub = start_fake_hub(vec![entry], Some("target-tok".into()), false).await;
        let dir = std::env::temp_dir().join(format!("pc-team-ext5b-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = TeamSyncStore::open(&dir, None).expect("open");
        store
            .update_config(None, None, Some(hub.base.clone()), None, None, None)
            .expect("cfg");
        // Bound identities are configured, but the per-target
        // outbound credential is not among them: the pull must
        // fail instead of ingesting unbound.
        store
            .update_peer_tokens(vec![PeerToken {
                token: "alice-peer-token".into(),
                author: "alice".into(),
                node_id: "node-a".into(),
            }])
            .expect("peer tokens");
        store
            .update_target_tokens(vec![PeerTargetToken {
                url: hub.base.clone(),
                token: "target-tok".into(),
            }])
            .expect("target tokens");
        let report = store.sync_with_peers().await;
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.contains("bound peer identity")),
            "{report:?}"
        );
        assert_eq!(report.pulled, 0);
        assert_eq!(store.status().entry_count, 0);
        assert_eq!(store.status().last_sync_unix, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ext29_corrupt_json_is_preserved_and_reported() {
        let dir = std::env::temp_dir().join(format!("pc-team-ext29-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("team-knowledge.json"), "this is not json {").expect("corrupt");
        let err = match TeamSyncStore::open(&dir, None) {
            Ok(_) => panic!("corrupt store must not open as empty"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("corrupt"), "{err}");
        let preserved: Vec<String> = std::fs::read_dir(&dir)
            .expect("read dir")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".corrupt-"))
            .collect();
        assert_eq!(preserved.len(), 1, "corrupt bytes preserved: {preserved:?}");
        assert!(
            !dir.join("team-knowledge.json").exists(),
            "corrupt file moved aside, defaults must not overwrite it"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ext3_publish_as_binds_identity() {
        let dir = std::env::temp_dir().join(format!("pc-team-ext3b-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = TeamSyncStore::open(&dir, None).expect("open");
        store
            .update_config(
                Some("localuser".into()),
                Some("local-node".into()),
                None,
                None,
                None,
                None,
            )
            .expect("cfg");
        let identity = PeerIdentity {
            author: Some("alice".into()),
            node_id: Some("node-a".into()),
        };
        // Explicit author disagreeing with the bound identity: rejected.
        assert!(
            store
                .publish_local_as(
                    "Spoof Note",
                    "infra",
                    "body",
                    vec![],
                    Some("mallory"),
                    Some(&identity)
                )
                .is_err()
        );
        // No explicit author: bound identity is used for author+node.
        let entry = store
            .publish_local_as(
                "Bound Note",
                "infra",
                "bound body",
                vec![],
                None,
                Some(&identity),
            )
            .expect("bound publish");
        assert_eq!(entry.author, "alice");
        assert_eq!(entry.node_id, "node-a");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
