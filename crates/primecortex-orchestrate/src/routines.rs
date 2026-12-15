//! Event-driven routines, webhook HMAC verification, scheduled digests,
//! and bundled/user plugins (Grok Bot + Muse + Hermes Plugins parity).

use hmac::{Hmac, Mac};
use primecortex_types::{PrimeCortexError, Result};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// File name inside `<data_dir>` storing automated routines.
pub const ROUTINES_FILE_NAME: &str = "routines.json";
/// Subdirectory inside `<data_dir>` holding installed plugins (`<slug>/plugin.toml`).
pub const PLUGINS_DIR_NAME: &str = "plugins";

type HmacSha256 = Hmac<Sha256>;

/// What triggers a [`RoutineSpec`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RoutineTrigger {
    /// Triggered by `POST /api/webhooks/<id>` (HMAC-SHA256 secret env var;
    /// signature covers `timestamp.body` unless `legacy_signature`).
    Webhook {
        /// Name of environment variable holding the shared secret (never the raw secret).
        #[serde(default)]
        secret_env: Option<String>,
        /// Event filter (e.g. `"push"`, `"*"`).
        #[serde(default = "wildcard_event")]
        event: String,
    },
    /// Recurring digest across named topics/sources.
    Digest {
        /// Digest topic label.
        topic: String,
        /// Source URLs or workspace globs to summarize.
        #[serde(default)]
        sources: Vec<String>,
        /// Interval in seconds (e.g. 86400 for daily).
        #[serde(default = "default_digest_secs")]
        every_secs: u64,
    },
    /// Periodic interval trigger.
    Interval {
        /// Interval in seconds.
        every_secs: u64,
    },
}

fn wildcard_event() -> String {
    "*".to_owned()
}

const fn default_digest_secs() -> u64 {
    86_400
}

/// Persisted event-driven or digest routine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutineSpec {
    /// Stable slug/id (used in `/api/webhooks/<id>`).
    pub id: String,
    /// Display name.
    pub name: String,
    /// Trigger configuration.
    pub trigger: RoutineTrigger,
    /// Prompt template passed to the agent when triggered (`{{payload}}` substituted).
    pub prompt: String,
    /// Optional working directory override.
    #[serde(default)]
    pub cwd: Option<String>,
    /// Whether this routine is active.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Opt-in only: also accept the legacy body-only HMAC form
    /// (no timestamp, replayable forever). Default `false`: webhook
    /// signatures must cover `timestamp.body` inside the ±300 s
    /// window (see [`verify_webhook_hmac_at`]).
    #[serde(default)]
    pub legacy_signature: bool,
    /// Last execution timestamp (Unix seconds).
    #[serde(default)]
    pub last_run_at: Option<i64>,
    /// Execution counter.
    #[serde(default)]
    pub run_count: u64,
}

const fn default_true() -> bool {
    true
}

impl RoutineSpec {
    /// Render the agent prompt for an incoming webhook payload or digest trigger.
    #[must_use]
    pub fn render_prompt(&self, payload: &str) -> String {
        if self.prompt.contains("{{payload}}") {
            self.prompt.replace("{{payload}}", payload)
        } else if payload.trim().is_empty() {
            self.prompt.clone()
        } else {
            format!(
                "{}\n\nEvent payload:\n{}",
                self.prompt.trim(),
                payload.trim()
            )
        }
    }
}

/// Persistent or in-memory store for [`RoutineSpec`] entries.
#[derive(Debug)]
pub struct RoutineStore {
    path: Option<PathBuf>,
    routines: Mutex<BTreeMap<String, RoutineSpec>>,
}

impl RoutineStore {
    /// In-memory routine store (tests).
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            path: None,
            routines: Mutex::new(BTreeMap::new()),
        }
    }

    /// Open or initialize `<data_dir>/routines.json`.
    pub fn open(data_dir: &Path) -> Result<Self> {
        let path = data_dir.join(ROUTINES_FILE_NAME);
        let mut map = BTreeMap::new();
        if path.exists() {
            let raw = std::fs::read_to_string(&path)
                .map_err(|e| PrimeCortexError::Storage(format!("read {}: {e}", path.display())))?;
            if !raw.trim().is_empty() {
                let items: Vec<RoutineSpec> = serde_json::from_str(&raw).map_err(|e| {
                    PrimeCortexError::InvalidInput(format!("parse {}: {e}", path.display()))
                })?;
                for r in items {
                    map.insert(r.id.clone(), r);
                }
            }
        }
        Ok(Self {
            path: Some(path),
            routines: Mutex::new(map),
        })
    }

    /// Insert or update a routine.
    pub fn upsert(&self, mut routine: RoutineSpec) -> Result<RoutineSpec> {
        routine.id = routine.id.trim().to_owned();
        if routine.id.is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "routine id cannot be empty".into(),
            ));
        }
        let mut guard = self
            .routines
            .lock()
            .map_err(|_| PrimeCortexError::Storage("routine store lock poisoned".into()))?;
        guard.insert(routine.id.clone(), routine.clone());
        self.flush_locked(&guard)?;
        Ok(routine)
    }

    /// Get a routine by id.
    pub fn get(&self, id: &str) -> Result<Option<RoutineSpec>> {
        let guard = self
            .routines
            .lock()
            .map_err(|_| PrimeCortexError::Storage("routine store lock poisoned".into()))?;
        Ok(guard.get(id).cloned())
    }

    /// List all routines sorted by id.
    pub fn list(&self) -> Result<Vec<RoutineSpec>> {
        let guard = self
            .routines
            .lock()
            .map_err(|_| PrimeCortexError::Storage("routine store lock poisoned".into()))?;
        Ok(guard.values().cloned().collect())
    }

    /// Record a routine execution (`last_run_at` + `run_count += 1`).
    pub fn mark_run(&self, id: &str) -> Result<()> {
        let mut guard = self
            .routines
            .lock()
            .map_err(|_| PrimeCortexError::Storage("routine store lock poisoned".into()))?;
        if let Some(r) = guard.get_mut(id) {
            r.last_run_at = Some(chrono::Utc::now().timestamp());
            r.run_count = r.run_count.saturating_add(1);
            self.flush_locked(&guard)?;
        }
        Ok(())
    }

    /// Delete a routine by id.
    pub fn delete(&self, id: &str) -> Result<bool> {
        let mut guard = self
            .routines
            .lock()
            .map_err(|_| PrimeCortexError::Storage("routine store lock poisoned".into()))?;
        let removed = guard.remove(id).is_some();
        if removed {
            self.flush_locked(&guard)?;
        }
        Ok(removed)
    }

    fn flush_locked(&self, map: &BTreeMap<String, RoutineSpec>) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                PrimeCortexError::Storage(format!("mkdir {}: {e}", parent.display()))
            })?;
        }
        let items: Vec<&RoutineSpec> = map.values().collect();
        let json = serde_json::to_string_pretty(&items)
            .map_err(|e| PrimeCortexError::Storage(format!("serialize routines: {e}")))?;
        std::fs::write(path, json)
            .map_err(|e| PrimeCortexError::Storage(format!("write {}: {e}", path.display())))?;
        Ok(())
    }
}

/// Constant-time HMAC-SHA256 verification for webhook signatures
/// (`sha256=<hex>` or raw `<hex>`).
///
/// This is the *legacy* body-only form: signatures are replayable
/// without expiry. Webhook endpoints must prefer
/// [`verify_webhook_hmac_at`]; this entry point is kept for the
/// explicit `legacy_signature = true` opt-in and direct callers.
#[must_use]
pub fn verify_webhook_hmac(secret: &str, body: &[u8], signature_header: &str) -> bool {
    verify_hmac_bytes(secret, body, signature_header)
}

fn verify_hmac_bytes(secret: &str, payload: &[u8], signature_header: &str) -> bool {
    let hex_str = signature_header
        .trim()
        .strip_prefix("sha256=")
        .unwrap_or_else(|| signature_header.trim());
    let Some(sig_bytes) = decode_hex(hex_str) else {
        return false;
    };
    let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(payload);
    mac.verify_slice(&sig_bytes).is_ok()
}

/// Maximum accepted clock skew (seconds) for webhook timestamps.
pub const SIGNATURE_MAX_SKEW_SECS: i64 = 300;

/// Timestamp-bound webhook verification: the signature must cover
/// `"{timestamp}." + body` exactly, and `timestamp` (unix seconds,
/// parsed from the `x-primecortex-timestamp` header value or a
/// `t=…` entry) must lie within ±[`SIGNATURE_MAX_SKEW_SECS`] of
/// `now_unix`. A missing/unparseable timestamp, an out-of-window
/// timestamp, or a body-only (legacy) signature all fail when
/// `legacy` is false.
///
/// Senders: `timestamp = <unix seconds>` header plus
/// `x-hub-signature-256: sha256=<hex of HMAC(secret, "{ts}.{body}")>`.
#[must_use]
pub fn verify_webhook_hmac_at(
    secret: &str,
    body: &[u8],
    signature_header: &str,
    timestamp_header: Option<&str>,
    now_unix: i64,
    legacy: bool,
) -> bool {
    if legacy && verify_hmac_bytes(secret, body, signature_header) {
        return true;
    }
    let Some(ts_raw) = timestamp_header else {
        return false;
    };
    let Some(ts) = parse_signature_timestamp(ts_raw) else {
        return false;
    };
    if ts.abs_diff(now_unix) > SIGNATURE_MAX_SKEW_SECS as u64 {
        return false;
    }
    let mut payload = format!("{ts}.").into_bytes();
    payload.extend_from_slice(body);
    verify_hmac_bytes(secret, &payload, signature_header)
}

/// Parse a webhook timestamp header: either a bare unix-seconds
/// integer or a `t=<unix>[,...]` form (Stripe-style).
#[must_use]
pub fn parse_signature_timestamp(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if let Ok(ts) = trimmed.parse::<i64>() {
        return Some(ts);
    }
    for part in trimmed.split(',') {
        let part = part.trim();
        if let Some(value) = part.strip_prefix("t=") {
            return value.trim().parse::<i64>().ok();
        }
    }
    None
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) || s.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    for i in (0..bytes.len()).step_by(2) {
        let hi = (bytes[i] as char).to_digit(16)?;
        let lo = (bytes[i + 1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

/// Manifest describing a bundled or user-installed plugin (`plugin.toml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginManifest {
    /// Plugin slug (e.g. `"git-workflow"`, `"rust-guardrails"`).
    pub name: String,
    /// Semver string.
    pub version: String,
    /// Short summary.
    pub description: String,
    /// Optional prompt addendum injected when enabled.
    #[serde(default)]
    pub prompt_addendum: String,
    /// Optional relative paths to bundled skills/rules/hooks.
    #[serde(default)]
    pub skills: Vec<String>,
    /// Whether this plugin is enabled.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

/// Bundled built-in plugin catalog + `<data_dir>/plugins/<slug>/plugin.toml` loader.
pub struct PluginStore;

impl PluginStore {
    /// Built-in plugins shipped inside the binary (zero external files needed).
    #[must_use]
    pub fn bundled() -> Vec<PluginManifest> {
        vec![
            PluginManifest {
                name: "rust-mastery".to_owned(),
                version: "0.1.0".to_owned(),
                description: "Fast cargo check/clippy/test workflows & strict Rust invariants."
                    .to_owned(),
                prompt_addendum:
                    "Run targeted `cargo check`/`cargo test` before claiming Rust changes pass."
                        .to_owned(),
                skills: vec!["rust-agent-harness".to_owned()],
                enabled: true,
            },
            PluginManifest {
                name: "security-sentinel".to_owned(),
                version: "0.1.0".to_owned(),
                description: "Lethal-trifecta awareness, secret redaction & safe-egress defaults."
                    .to_owned(),
                prompt_addendum: "Never expose tokens or secrets; verify untrusted web/MCP data."
                    .to_owned(),
                skills: vec![],
                enabled: true,
            },
            PluginManifest {
                name: "daily-digest".to_owned(),
                version: "0.1.0".to_owned(),
                description: "Scheduled repository & topic digest generator.".to_owned(),
                prompt_addendum: String::new(),
                skills: vec![],
                enabled: true,
            },
        ]
    }

    /// Installable catalog plugins (Hermes-compatible plugin store entries).
    #[must_use]
    pub fn catalog() -> Vec<PluginManifest> {
        let mut all = Self::bundled();
        all.extend([
            PluginManifest {
                name: "git-flow".to_owned(),
                version: "0.1.0".to_owned(),
                description: "Clean conventional commits, branch hygiene & safe diff checks."
                    .to_owned(),
                prompt_addendum:
                    "Inspect `git status` and `git diff` before staging or committing changes."
                        .to_owned(),
                skills: vec![],
                enabled: true,
            },
            PluginManifest {
                name: "docker-ops".to_owned(),
                version: "0.1.0".to_owned(),
                description: "Compose stack inspection, health checks & zero-downtime updates."
                    .to_owned(),
                prompt_addendum:
                    "Validate `docker compose config` and check container health after deploys."
                        .to_owned(),
                skills: vec![],
                enabled: true,
            },
            PluginManifest {
                name: "code-reviewer".to_owned(),
                version: "0.1.0".to_owned(),
                description: "Adversarial PR/diff review for edge cases, races & regressions."
                    .to_owned(),
                prompt_addendum:
                    "Review diffs for error handling, concurrency hazards, and missing tests."
                        .to_owned(),
                skills: vec![],
                enabled: true,
            },
            PluginManifest {
                name: "tdd-guard".to_owned(),
                version: "0.1.0".to_owned(),
                description: "Test-first verification discipline: failing test before fix."
                    .to_owned(),
                prompt_addendum:
                    "Reproduce bugs with a failing unit/integration test before editing code."
                        .to_owned(),
                skills: vec![],
                enabled: true,
            },
            PluginManifest {
                name: "research-deep".to_owned(),
                version: "0.1.0".to_owned(),
                description: "Multi-source web/repo verification with explicit citations."
                    .to_owned(),
                prompt_addendum:
                    "Cross-check fetched sources and cite exact URLs/paths rather than guessing."
                        .to_owned(),
                skills: vec![],
                enabled: true,
            },
            PluginManifest {
                name: "sql-architect".to_owned(),
                version: "0.1.0".to_owned(),
                description: "SQLite/Postgres schema migrations, indexes & parameterized queries."
                    .to_owned(),
                prompt_addendum:
                    "Make schema migrations idempotent and always use parameterized queries."
                        .to_owned(),
                skills: vec![],
                enabled: true,
            },
            PluginManifest {
                name: "frontend-craft".to_owned(),
                version: "0.1.0".to_owned(),
                description: "High-contrast responsive UI design without generic AI slop."
                    .to_owned(),
                prompt_addendum:
                    "Check desktop & mobile layouts, keyboard focus, and contrast before finishing."
                        .to_owned(),
                skills: vec![],
                enabled: true,
            },
        ]);
        all
    }

    fn validate_slug(name: &str) -> Result<String> {
        let slug = name.trim();
        if slug.is_empty()
            || slug.contains('/')
            || slug.contains('\\')
            || slug.contains("..")
            || slug.chars().any(char::is_whitespace)
        {
            return Err(PrimeCortexError::InvalidInput(format!(
                "invalid plugin name: {slug}"
            )));
        }
        Ok(slug.to_owned())
    }

    fn write_manifest(data_dir: &Path, manifest: &PluginManifest) -> Result<PathBuf> {
        let slug = Self::validate_slug(&manifest.name)?;
        let dir = data_dir.join(PLUGINS_DIR_NAME).join(&slug);
        std::fs::create_dir_all(&dir)
            .map_err(|e| PrimeCortexError::Storage(format!("mkdir {}: {e}", dir.display())))?;
        let toml_text = toml::to_string_pretty(manifest)
            .map_err(|e| PrimeCortexError::Storage(format!("serialize plugin.toml: {e}")))?;
        let path = dir.join("plugin.toml");
        std::fs::write(&path, toml_text)
            .map_err(|e| PrimeCortexError::Storage(format!("write {}: {e}", path.display())))?;
        Ok(path)
    }

    /// List bundled plugins merged with user plugins from `<data_dir>/plugins/*/plugin.toml`.
    pub fn list(data_dir: &Path) -> Result<Vec<PluginManifest>> {
        let mut by_name: BTreeMap<String, PluginManifest> = Self::bundled()
            .into_iter()
            .map(|p| (p.name.clone(), p))
            .collect();
        let plugins_dir = data_dir.join(PLUGINS_DIR_NAME);
        if plugins_dir.is_dir() {
            let entries = std::fs::read_dir(&plugins_dir).map_err(|e| {
                PrimeCortexError::Storage(format!("read {}: {e}", plugins_dir.display()))
            })?;
            for entry in entries.flatten() {
                let manifest = entry.path().join("plugin.toml");
                if manifest.is_file() {
                    let raw = std::fs::read_to_string(&manifest).map_err(|e| {
                        PrimeCortexError::Storage(format!("read {}: {e}", manifest.display()))
                    })?;
                    let parsed: PluginManifest = toml::from_str(&raw).map_err(|e| {
                        PrimeCortexError::InvalidInput(format!("parse {}: {e}", manifest.display()))
                    })?;
                    by_name.insert(parsed.name.clone(), parsed);
                }
            }
        }
        Ok(by_name.into_values().collect())
    }

    /// Create and enable a custom user plugin manifest under `<data_dir>/plugins/<slug>/plugin.toml`.
    pub fn create_custom(data_dir: &Path, name: &str, description: &str) -> Result<PluginManifest> {
        let slug = Self::validate_slug(name)?;
        let manifest = PluginManifest {
            name: slug,
            version: "0.1.0".to_owned(),
            description: description.trim().to_owned(),
            prompt_addendum: String::new(),
            skills: Vec::new(),
            enabled: true,
        };
        Self::write_manifest(data_dir, &manifest)?;
        Ok(manifest)
    }

    /// Install a curated catalog plugin by name into `<data_dir>/plugins/<name>/plugin.toml`.
    pub fn install_from_catalog(data_dir: &Path, name: &str) -> Result<PluginManifest> {
        let needle = name.trim();
        let mut manifest = Self::catalog()
            .into_iter()
            .find(|p| p.name.eq_ignore_ascii_case(needle))
            .ok_or_else(|| {
                PrimeCortexError::NotFound(format!("catalog plugin `{needle}` not found"))
            })?;
        manifest.enabled = true;
        Self::write_manifest(data_dir, &manifest)?;
        Ok(manifest)
    }

    /// Install a plugin from a local `plugin.toml` file or directory containing `plugin.toml`.
    pub fn install_from_path(data_dir: &Path, source: &Path) -> Result<PluginManifest> {
        let manifest_path = if source.is_dir() {
            source.join("plugin.toml")
        } else {
            source.to_path_buf()
        };
        let raw = std::fs::read_to_string(&manifest_path).map_err(|e| {
            PrimeCortexError::Storage(format!("read {}: {e}", manifest_path.display()))
        })?;
        let manifest: PluginManifest = toml::from_str(&raw).map_err(|e| {
            PrimeCortexError::InvalidInput(format!("parse {}: {e}", manifest_path.display()))
        })?;
        Self::write_manifest(data_dir, &manifest)?;
        Ok(manifest)
    }

    /// Enable or disable any plugin (bundled or user-installed) by persisting `<data_dir>/plugins/<name>/plugin.toml`.
    pub fn set_enabled(data_dir: &Path, name: &str, enabled: bool) -> Result<PluginManifest> {
        let slug = Self::validate_slug(name)?;
        let mut current = Self::list(data_dir)?
            .into_iter()
            .find(|p| p.name == slug)
            .ok_or_else(|| PrimeCortexError::NotFound(format!("plugin `{slug}` not found")))?;
        current.enabled = enabled;
        Self::write_manifest(data_dir, &current)?;
        Ok(current)
    }

    /// Remove a user-installed plugin directory from `<data_dir>/plugins/<name>`.
    pub fn remove(data_dir: &Path, name: &str) -> Result<bool> {
        let slug = Self::validate_slug(name)?;
        let dir = data_dir.join(PLUGINS_DIR_NAME).join(&slug);
        if !dir.exists() {
            return Ok(false);
        }
        std::fs::remove_dir_all(&dir)
            .map_err(|e| PrimeCortexError::Storage(format!("remove {}: {e}", dir.display())))?;
        Ok(true)
    }

    /// Combined prompt addendum of all enabled plugins.
    #[must_use]
    pub fn active_prompt_addendum(data_dir: &Path) -> String {
        let Ok(list) = Self::list(data_dir) else {
            return String::new();
        };
        let parts: Vec<String> = list
            .into_iter()
            .filter(|p| p.enabled && !p.prompt_addendum.trim().is_empty())
            .map(|p| format!("- [{}] {}", p.name, p.prompt_addendum.trim()))
            .collect();
        if parts.is_empty() {
            String::new()
        } else {
            format!("## Active plugins\n{}", parts.join("\n"))
        }
    }

    /// Scaffold a user plugin under `<data_dir>/plugins/<name>/plugin.toml`.
    pub fn init(data_dir: &Path, name: &str, description: &str) -> Result<PathBuf> {
        let slug = Self::validate_slug(name)?;
        let manifest = PluginManifest {
            name: slug,
            version: "0.1.0".to_owned(),
            description: description.to_owned(),
            prompt_addendum: String::new(),
            skills: Vec::new(),
            enabled: true,
        };
        Self::write_manifest(data_dir, &manifest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webhook_hmac_verification_accepts_valid_and_rejects_tampered() {
        let secret = "super-secret-key";
        let body = br#"{"event":"push","repo":"primecortex"}"#;
        let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body);
        let sig_bytes = mac.finalize().into_bytes();
        let hex: String = sig_bytes.iter().map(|b| format!("{b:02x}")).collect();

        assert!(verify_webhook_hmac(secret, body, &format!("sha256={hex}")));
        assert!(verify_webhook_hmac(secret, body, &hex));
        assert!(!verify_webhook_hmac(
            secret,
            b"tampered",
            &format!("sha256={hex}")
        ));
        assert!(!verify_webhook_hmac(secret, body, "sha256=deadbeef"));
    }

    fn sign(secret: &str, payload: &[u8]) -> String {
        let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(payload);
        let sig_bytes = mac.finalize().into_bytes();
        let hex: String = sig_bytes.iter().map(|b| format!("{b:02x}")).collect();
        format!("sha256={hex}")
    }

    #[test]
    fn timestamp_bound_hmac_rejects_replay_and_outside_window() {
        let secret = "super-secret-key";
        let body = br#"{"event":"push"}"#;
        let now: i64 = 1_700_000_000;

        // Fresh timestamp-bound signature verifies.
        let ts = now - 60;
        let mut payload = format!("{ts}.").into_bytes();
        payload.extend_from_slice(body);
        let sig = sign(secret, &payload);
        assert!(verify_webhook_hmac_at(
            secret,
            body,
            &sig,
            Some(&ts.to_string()),
            now,
            false
        ));
        // t=… header form parses too.
        assert!(verify_webhook_hmac_at(
            secret,
            body,
            &sig,
            Some(&format!("t={ts}")),
            now,
            false
        ));

        // Replayed after the window closed: rejected.
        assert!(!verify_webhook_hmac_at(
            secret,
            body,
            &sig,
            Some(&ts.to_string()),
            now + 301,
            false
        ));
        // Far-future timestamp: rejected.
        assert!(!verify_webhook_hmac_at(
            secret,
            body,
            &sig,
            Some(&(now + 301).to_string()),
            now,
            false
        ));
        // Missing timestamp: rejected (the old body-only acceptance).
        assert!(!verify_webhook_hmac_at(
            secret, body, &sig, None, now, false
        ));

        // Legacy body-only signature: rejected by default, accepted
        // only behind the explicit legacy opt-in.
        let legacy_sig = sign(secret, body);
        assert!(!verify_webhook_hmac_at(
            secret,
            body,
            &legacy_sig,
            None,
            now,
            false
        ));
        assert!(verify_webhook_hmac_at(
            secret,
            body,
            &legacy_sig,
            None,
            now,
            true
        ));
        // The legacy helper itself still verifies the old form.
        assert!(verify_webhook_hmac(secret, body, &legacy_sig));
    }

    #[test]
    fn routine_store_and_plugin_store_work_end_to_end() {
        let dir = std::env::temp_dir().join(format!("pc-routines-{}", uuid::Uuid::new_v4()));
        let store = RoutineStore::open(&dir).expect("open");
        let r = store
            .upsert(RoutineSpec {
                id: "ci-watch".into(),
                name: "CI Watcher".into(),
                trigger: RoutineTrigger::Digest {
                    topic: "Rust CI".into(),
                    sources: vec!["cargo test".into()],
                    every_secs: 3600,
                },
                prompt: "Summarize {{payload}}".into(),
                cwd: None,
                enabled: true,
                legacy_signature: false,
                last_run_at: None,
                run_count: 0,
            })
            .expect("upsert");
        assert_eq!(r.render_prompt("green build"), "Summarize green build");
        store.mark_run("ci-watch").expect("mark_run");
        assert_eq!(store.get("ci-watch").unwrap().unwrap().run_count, 1);

        PluginStore::init(&dir, "my-ext", "Custom workflow").expect("init plugin");
        let plugins = PluginStore::list(&dir).expect("list plugins");
        assert!(plugins.iter().any(|p| p.name == "rust-mastery"));
        assert!(plugins.iter().any(|p| p.name == "my-ext"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
