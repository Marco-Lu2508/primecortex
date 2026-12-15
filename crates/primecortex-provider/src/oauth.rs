//! Pure-Rust OAuth 2.0 (PKCE + Device Code + Refresh Token) engine for
//! subscription-backed AI providers:
//! - `openai-codex` (ChatGPT Plus / Pro / Codex OAuth PKCE)
//! - `anthropic-oauth` (Claude OAuth PKCE)
//! - `google-oauth` (Google / Gemini Code Assist OAuth PKCE)
//! - `kiro` (AWS Builder ID / Kiro OAuth Device-Code & token import)
//!
//! Tokens are stored atomically with mode `0600` (Unix) in
//! `<data-dir>/oauth_tokens.json` and are never exposed unmasked in logs or UIs.

use crate::base64url_encode;
use crate::catalog::mask_key;
use crate::http_client::http_client_with_request_timeout;
use primecortex_types::{PrimeCortexError, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// File name under `<data-dir>` holding persisted OAuth tokens (mode `0600`).
pub const OAUTH_TOKENS_FILE: &str = "oauth_tokens.json";

/// Supported OAuth flow kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OAuthFlowKind {
    /// Browser authorization code + RFC 7636 PKCE (`S256`).
    Pkce,
    /// RFC 8628 Device Authorization Grant (headless / CLI friendly).
    DeviceCode,
}

/// Static OAuth profile metadata for a provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthProviderProfile {
    /// Provider slug (`openai-codex`, `anthropic-oauth`, `google-oauth`, `kiro`).
    pub provider_id: &'static str,
    /// Human-readable label shown in CLI/Web login UI.
    pub label: &'static str,
    /// Preferred flow type.
    pub flow: OAuthFlowKind,
    /// Authorization URL (or device authorization endpoint for `DeviceCode`).
    pub authorize_url: &'static str,
    /// Token exchange / refresh URL.
    pub token_url: &'static str,
    /// Default client ID (can be overridden by env var).
    pub default_client_id: &'static str,
    /// Optional env var overriding the client ID.
    pub client_id_env: &'static str,
    /// Default scopes requested.
    pub scopes: &'static str,
    /// Default localhost callback URI for PKCE flows.
    pub redirect_uri: &'static str,
    /// Short note shown to the user before login.
    pub note: &'static str,
}

/// Built-in OAuth provider profiles.
pub const OAUTH_PROFILES: &[OAuthProviderProfile] = &[
    OAuthProviderProfile {
        provider_id: "openai-codex",
        label: "OpenAI / ChatGPT Codex (OAuth)",
        flow: OAuthFlowKind::Pkce,
        authorize_url: "https://auth.openai.com/oauth/authorize",
        token_url: "https://auth.openai.com/oauth/token",
        default_client_id: "app_EMoamEEZ73f0CkXaXp7hrann",
        client_id_env: "OPENAI_OAUTH_CLIENT_ID",
        scopes: "openid profile email offline_access",
        redirect_uri: "http://localhost:1455/auth/callback",
        note: "Use your ChatGPT Plus / Pro / Team subscription via PKCE OAuth.",
    },
    OAuthProviderProfile {
        provider_id: "anthropic-oauth",
        label: "Anthropic Claude (OAuth)",
        flow: OAuthFlowKind::Pkce,
        authorize_url: "https://claude.ai/oauth/authorize",
        token_url: "https://console.anthropic.com/v1/oauth/token",
        default_client_id: "9d1c250a-e61b-44d9-88ed-5944d1962f5e",
        client_id_env: "ANTHROPIC_OAUTH_CLIENT_ID",
        scopes: "org:create_api_key user:profile user:inference",
        redirect_uri: "https://console.anthropic.com/oauth/code/callback",
        note: "PKCE OAuth login (paste authorization code if redirect is remote).",
    },
    OAuthProviderProfile {
        provider_id: "google-oauth",
        label: "Google Gemini / Vertex (OAuth)",
        flow: OAuthFlowKind::Pkce,
        authorize_url: "https://accounts.google.com/o/oauth2/v2/auth",
        token_url: "https://oauth2.googleapis.com/token",
        default_client_id: "",
        client_id_env: "GOOGLE_OAUTH_CLIENT_ID",
        scopes: "https://www.googleapis.com/auth/cloud-platform https://www.googleapis.com/auth/generative-language",
        redirect_uri: "http://localhost:8085/oauth2callback",
        note: "Google OAuth PKCE for Gemini / Vertex AI (set GOOGLE_OAUTH_CLIENT_ID or import gcloud ADC).",
    },
    OAuthProviderProfile {
        provider_id: "kiro",
        label: "AWS Kiro / Builder ID (OAuth)",
        flow: OAuthFlowKind::DeviceCode,
        authorize_url: "https://oidc.us-east-1.amazonaws.com/device_authorization",
        token_url: "https://oidc.us-east-1.amazonaws.com/token",
        default_client_id: "",
        client_id_env: "KIRO_OAUTH_CLIENT_ID",
        scopes: "codewhisperer:completions codewhisperer:analysis codewhisperer:conversations",
        redirect_uri: "http://127.0.0.1:49153/oauth/callback",
        note: "AWS Builder ID / Kiro device login or existing Kiro CLI token import (~/.aws/sso/cache).",
    },
];

/// Look up an OAuth profile by provider slug (supports aliases like `openai`, `anthropic`, `google`).
#[must_use]
pub fn find_oauth_profile(provider_id: &str) -> Option<&'static OAuthProviderProfile> {
    let needle = provider_id.trim().to_ascii_lowercase();
    let mapped = match needle.as_str() {
        "openai" | "codex" | "chatgpt" => "openai-codex",
        "anthropic" | "claude" => "anthropic-oauth",
        "google" | "gemini" | "google-vertex" | "vertex" => "google-oauth",
        "kiro" | "aws-kiro" | "builder-id" => "kiro",
        other => other,
    };
    OAUTH_PROFILES.iter().find(|p| p.provider_id == mapped)
}

/// Generated RFC 7636 PKCE pair + authorization URL ready to open in a browser.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PkceSession {
    /// Provider slug.
    pub provider_id: String,
    /// Random state parameter to validate callback.
    pub state: String,
    /// Secret PKCE code_verifier (kept locally, sent only on token exchange).
    pub code_verifier: String,
    /// `BASE64URL(SHA256(code_verifier))`.
    pub code_challenge: String,
    /// Complete URL for the user to open in their browser.
    pub authorize_url: String,
    /// Redirect URI encoded in `authorize_url`.
    pub redirect_uri: String,
}

/// Persisted OAuth token entry for one provider.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredOAuthToken {
    /// Bearer access token.
    pub access_token: String,
    /// Optional refresh token for silent renewal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    /// Token type (usually `Bearer`).
    #[serde(default = "default_bearer")]
    pub token_type: String,
    /// Unix epoch seconds when `access_token` expires (if known).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_unix: Option<i64>,
    /// Optional account email / label (non-secret).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_hint: Option<String>,
    /// Custom token URL override (used for refresh / local tests).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_url: Option<String>,
    /// Client ID used when obtaining this token (needed for refresh).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
}

impl std::fmt::Debug for PkceSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PkceSession")
            .field("provider_id", &self.provider_id)
            .field("state", &crate::redacted_debug(&self.state))
            .field("code_verifier", &crate::redacted_debug(&self.code_verifier))
            .field("code_challenge", &self.code_challenge)
            .field("authorize_url", &self.authorize_url)
            .field("redirect_uri", &self.redirect_uri)
            .finish()
    }
}

impl std::fmt::Debug for StoredOAuthToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredOAuthToken")
            .field("access_token", &crate::redacted_debug(&self.access_token))
            .field(
                "refresh_token",
                &self.refresh_token.as_deref().map(crate::redacted_debug),
            )
            .field("token_type", &self.token_type)
            .field("expires_at_unix", &self.expires_at_unix)
            .field("account_hint", &self.account_hint)
            .field("token_url", &self.token_url)
            .field("client_id", &self.client_id)
            .finish()
    }
}

fn default_bearer() -> String {
    "Bearer".to_owned()
}

impl StoredOAuthToken {
    /// Whether the token is expired (with a 60-second safety margin).
    #[must_use]
    pub fn is_expired(&self) -> bool {
        let Some(exp) = self.expires_at_unix else {
            return false;
        };
        now_unix() + 60 >= exp
    }

    /// Masked summary safe for API/UI responses.
    #[must_use]
    pub fn safe_summary(&self) -> serde_json::Value {
        serde_json::json!({
            "connected": !self.access_token.is_empty(),
            "token_preview": mask_key(&self.access_token),
            "has_refresh_token": self.refresh_token.as_deref().is_some_and(|s| !s.is_empty()),
            "expired": self.is_expired(),
            "expires_at_unix": self.expires_at_unix,
            "account_hint": self.account_hint,
        })
    }
}

/// Persisted `<data-dir>/oauth_tokens.json` store.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OAuthTokenStore {
    /// Saved tokens keyed by provider slug.
    #[serde(default)]
    pub tokens: BTreeMap<String, StoredOAuthToken>,
}

impl OAuthTokenStore {
    /// Path to `<data-dir>/oauth_tokens.json`.
    #[must_use]
    pub fn path(data_dir: &Path) -> PathBuf {
        data_dir.join(OAUTH_TOKENS_FILE)
    }

    /// Load persisted tokens (empty store if absent).
    pub fn load(data_dir: &Path) -> Result<Self> {
        let path = Self::path(data_dir);
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(&path)
            .map_err(|e| PrimeCortexError::Storage(format!("read {}: {e}", path.display())))?;
        serde_json::from_str(&raw)
            .map_err(|e| PrimeCortexError::Storage(format!("parse {}: {e}", path.display())))
    }

    /// Path to the advisory lock file guarding load-modify-write
    /// cycles on the token store (D16).
    #[must_use]
    pub fn lock_path(data_dir: &Path) -> PathBuf {
        data_dir.join(format!("{OAUTH_TOKENS_FILE}.lock"))
    }

    /// Acquire the cross-process store lock (`File::lock`); the
    /// returned file must stay alive for the whole critical
    /// section. Callers always load fresh AFTER acquiring it.
    fn lock_store(data_dir: &Path) -> Result<std::fs::File> {
        std::fs::create_dir_all(data_dir)
            .map_err(|e| PrimeCortexError::Storage(format!("mkdir {}: {e}", data_dir.display())))?;
        let path = Self::lock_path(data_dir);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| PrimeCortexError::Storage(format!("open {}: {e}", path.display())))?;
        file.lock()
            .map_err(|e| PrimeCortexError::Storage(format!("lock {}: {e}", path.display())))?;
        Ok(file)
    }

    /// Save atomically under the store lock (`0o600` on Unix).
    pub fn save(&self, data_dir: &Path) -> Result<()> {
        let _guard = Self::lock_store(data_dir)?;
        self.save_locked(data_dir)
    }

    /// Save assuming the caller already holds [`Self::lock_store`].
    fn save_locked(&self, data_dir: &Path) -> Result<()> {
        std::fs::create_dir_all(data_dir)
            .map_err(|e| PrimeCortexError::Storage(format!("mkdir {}: {e}", data_dir.display())))?;
        let path = Self::path(data_dir);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp = data_dir.join(format!(
            ".{OAUTH_TOKENS_FILE}.tmp.{}.{nanos}",
            std::process::id()
        ));
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| PrimeCortexError::Storage(format!("serialize oauth tokens: {e}")))?;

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
            std::fs::write(&tmp, json.as_bytes())
                .map_err(|e| PrimeCortexError::Storage(format!("write {}: {e}", tmp.display())))?;
        }
        std::fs::rename(&tmp, &path)
            .map_err(|e| PrimeCortexError::Storage(format!("rename {}: {e}", path.display())))?;
        Ok(())
    }

    /// Get a stored token by provider id (also checking normalized OAuth alias).
    #[must_use]
    pub fn get(&self, provider_id: &str) -> Option<&StoredOAuthToken> {
        if let Some(t) = self.tokens.get(provider_id) {
            return Some(t);
        }
        if let Some(prof) = find_oauth_profile(provider_id) {
            return self.tokens.get(prof.provider_id);
        }
        None
    }

    fn provider_key(provider_id: &str) -> String {
        find_oauth_profile(provider_id)
            .map(|p| p.provider_id.to_owned())
            .unwrap_or_else(|| provider_id.trim().to_ascii_lowercase())
    }

    /// Store or replace a token and persist immediately. The
    /// write reloads the on-disk store under the file lock first,
    /// so a stale in-memory copy cannot clobber another
    /// process's tokens (D16).
    pub fn upsert(
        &mut self,
        provider_id: &str,
        token: StoredOAuthToken,
        data_dir: &Path,
    ) -> Result<()> {
        let key = Self::provider_key(provider_id);
        let _guard = Self::lock_store(data_dir)?;
        let mut fresh = Self::load(data_dir)?;
        fresh.tokens.insert(key, token);
        fresh.save_locked(data_dir)?;
        *self = fresh;
        Ok(())
    }

    /// Compare-and-swap upsert used by refresh: the new token is
    /// written only when the on-disk access token still equals
    /// `expected_access` (D16). Returns `false` (writing nothing)
    /// when another process refreshed first.
    pub fn cas_upsert(
        &mut self,
        provider_id: &str,
        expected_access: Option<&str>,
        token: StoredOAuthToken,
        data_dir: &Path,
    ) -> Result<bool> {
        let key = Self::provider_key(provider_id);
        let _guard = Self::lock_store(data_dir)?;
        let mut fresh = Self::load(data_dir)?;
        let current = fresh.tokens.get(&key).map(|t| t.access_token.as_str());
        if current != expected_access {
            *self = fresh;
            return Ok(false);
        }
        fresh.tokens.insert(key, token);
        fresh.save_locked(data_dir)?;
        *self = fresh;
        Ok(true)
    }

    /// Remove a stored token and persist (locked reload-modify-write).
    pub fn remove(&mut self, provider_id: &str, data_dir: &Path) -> Result<bool> {
        let key = Self::provider_key(provider_id);
        let _guard = Self::lock_store(data_dir)?;
        let mut fresh = Self::load(data_dir)?;
        let existed = fresh.tokens.remove(&key).is_some();
        fresh.save_locked(data_dir)?;
        *self = fresh;
        Ok(existed)
    }
}

/// Start a PKCE OAuth authorization session for `profile`.
pub fn start_pkce_session(
    profile: &OAuthProviderProfile,
    client_id_override: Option<&str>,
    redirect_uri_override: Option<&str>,
) -> Result<PkceSession> {
    let client_id = resolve_client_id(profile, client_id_override);
    if client_id.is_empty() {
        return Err(PrimeCortexError::InvalidInput(format!(
            "OAuth client_id required for {} (set {} or pass client_id)",
            profile.provider_id, profile.client_id_env
        )));
    }
    let redirect_uri = redirect_uri_override
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(profile.redirect_uri)
        .to_owned();
    let code_verifier = random_urlsafe_token(48)?;
    let code_challenge = pkce_s256_challenge(&code_verifier);
    let state = random_urlsafe_token(24)?;

    let authorize_url = format!(
        "{}?response_type=code&client_id={}&redirect_uri={}&scope={}&state={}&code_challenge={}&code_challenge_method=S256",
        profile.authorize_url,
        url_encode(&client_id),
        url_encode(&redirect_uri),
        url_encode(profile.scopes),
        url_encode(&state),
        url_encode(&code_challenge),
    );

    Ok(PkceSession {
        provider_id: profile.provider_id.to_owned(),
        state,
        code_verifier,
        code_challenge,
        authorize_url,
        redirect_uri,
    })
}

/// Exchange a PKCE authorization `code` for access + refresh tokens.
pub async fn exchange_pkce_code(
    profile: &OAuthProviderProfile,
    session: &PkceSession,
    code: &str,
    client_id_override: Option<&str>,
    token_url_override: Option<&str>,
) -> Result<StoredOAuthToken> {
    let client_id = resolve_client_id(profile, client_id_override);
    let token_url = token_url_override.unwrap_or(profile.token_url);
    let client = http_client_with_request_timeout(Some(std::time::Duration::from_secs(20)))?;
    let send = client
        .post(token_url)
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", client_id.as_str()),
            ("code", code.trim()),
            ("redirect_uri", session.redirect_uri.as_str()),
            ("code_verifier", session.code_verifier.as_str()),
        ])
        .send();
    let resp = tokio::time::timeout(std::time::Duration::from_secs(20), send)
        .await
        .map_err(|_| PrimeCortexError::Provider("oauth token exchange timed out".into()))?
        .map_err(|e| PrimeCortexError::Provider(format!("oauth token exchange failed: {e}")))?;
    if !resp.status().is_success() {
        let status = resp.status();
        // PROV-6: capped prefix read (client total timeout also bounds it).
        let bytes = crate::http_client::read_body_prefix(resp, 8 * 1024).await;
        let body = String::from_utf8_lossy(&bytes);
        return Err(PrimeCortexError::Provider(format!(
            "oauth token exchange HTTP {status}: {}",
            body.chars().take(240).collect::<String>()
        )));
    }
    let val: serde_json::Value =
        crate::http_client::read_json_capped(resp)
            .await
            .map_err(|e| PrimeCortexError::Provider(format!("oauth token json: {e}")))?;
    parse_token_response(&val, Some(token_url.to_owned()), Some(client_id))
}

/// Silently refresh an expired [`StoredOAuthToken`] using its `refresh_token`.
pub async fn refresh_oauth_token(
    profile: &OAuthProviderProfile,
    existing: &StoredOAuthToken,
) -> Result<StoredOAuthToken> {
    let Some(refresh) = existing.refresh_token.as_deref().filter(|s| !s.is_empty()) else {
        return Err(PrimeCortexError::Provider(format!(
            "no refresh_token saved for {}; run OAuth login again",
            profile.provider_id
        )));
    };
    let token_url = existing.token_url.as_deref().unwrap_or(profile.token_url);
    let client_id = existing
        .client_id
        .clone()
        .unwrap_or_else(|| resolve_client_id(profile, None));
    let client = http_client_with_request_timeout(Some(std::time::Duration::from_secs(20)))?;
    let send = client
        .post(token_url)
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", client_id.as_str()),
            ("refresh_token", refresh),
        ])
        .send();
    let resp = tokio::time::timeout(std::time::Duration::from_secs(20), send)
        .await
        .map_err(|_| PrimeCortexError::Provider("oauth refresh timed out".into()))?
        .map_err(|e| PrimeCortexError::Provider(format!("oauth refresh failed: {e}")))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let bytes = crate::http_client::read_body_prefix(resp, 8 * 1024).await;
        let body = String::from_utf8_lossy(&bytes);
        return Err(PrimeCortexError::Provider(format!(
            "oauth refresh HTTP {status}: {}",
            body.chars().take(240).collect::<String>()
        )));
    }
    let val: serde_json::Value =
        crate::http_client::read_json_capped(resp)
            .await
            .map_err(|e| PrimeCortexError::Provider(format!("oauth refresh json: {e}")))?;
    let mut updated = parse_token_response(&val, Some(token_url.to_owned()), Some(client_id))?;
    if updated.refresh_token.is_none() {
        updated.refresh_token = existing.refresh_token.clone();
    }
    Ok(updated)
}

/// Refresh the stored token for `provider_id` and persist it with
/// compare-and-swap (D16): the network refresh runs unlocked, the
/// write only lands when nobody else refreshed in between; on a
/// lost race the winner's token is reloaded and returned. A
/// still-valid stored token is returned without any network call.
pub async fn refresh_oauth_token_and_store(
    profile: &OAuthProviderProfile,
    provider_id: &str,
    data_dir: &Path,
) -> Result<StoredOAuthToken> {
    for _round in 0..2 {
        let mut store = OAuthTokenStore::load(data_dir)?;
        let existing = store.get(provider_id).cloned().ok_or_else(|| {
            PrimeCortexError::Provider(format!(
                "no OAuth token saved for {provider_id}; run login first"
            ))
        })?;
        if !existing.is_expired() {
            return Ok(existing);
        }
        let updated = refresh_oauth_token(profile, &existing).await?;
        if store.cas_upsert(
            provider_id,
            Some(&existing.access_token),
            updated.clone(),
            data_dir,
        )? {
            return Ok(updated);
        }
        // Lost the race: loop reloads the winner's token (and
        // returns it above when it is still valid).
    }
    let store = OAuthTokenStore::load(data_dir)?;
    store.get(provider_id).cloned().ok_or_else(|| {
        PrimeCortexError::Provider(format!(
            "no OAuth token saved for {provider_id}; run login first"
        ))
    })
}

fn parse_token_response(
    val: &serde_json::Value,
    token_url: Option<String>,
    client_id: Option<String>,
) -> Result<StoredOAuthToken> {
    let access_token = val
        .get("access_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| PrimeCortexError::Provider("oauth response missing access_token".into()))?
        .to_owned();
    let refresh_token = val
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let token_type = val
        .get("token_type")
        .and_then(|v| v.as_str())
        .unwrap_or("Bearer")
        .to_owned();
    let expires_at_unix = val
        .get("expires_in")
        .and_then(|v| v.as_i64())
        .map(|secs| now_unix() + secs);
    Ok(StoredOAuthToken {
        access_token,
        refresh_token,
        token_type,
        expires_at_unix,
        account_hint: None,
        token_url,
        client_id,
    })
}

fn resolve_client_id(profile: &OAuthProviderProfile, override_id: Option<&str>) -> String {
    if let Some(cid) = override_id.map(str::trim).filter(|s| !s.is_empty()) {
        return cid.to_owned();
    }
    if !profile.client_id_env.is_empty()
        && let Ok(env_val) = std::env::var(profile.client_id_env)
        && !env_val.trim().is_empty()
    {
        return env_val.trim().to_owned();
    }
    profile.default_client_id.to_owned()
}

/// Compute RFC 7636 `S256` challenge: `BASE64URL-NOPAD(SHA256(verifier))`.
#[must_use]
pub fn pkce_s256_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    base64url_encode(&digest)
}

fn random_urlsafe_token(bytes_len: usize) -> Result<String> {
    // D16: OS randomness from `ring` on EVERY platform — no
    // /dev/urandom fast path and no time+PID fallback whose output
    // an attacker who knows the clock could predict.
    let mut buf = vec![0u8; bytes_len];
    use ring::rand::SecureRandom as _;
    ring::rand::SystemRandom::new()
        .fill(&mut buf)
        .map_err(|e| PrimeCortexError::Provider(format!("secure random generation failed: {e}")))?;
    Ok(base64url_encode(&buf))
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc7636_pkce_s256_vector_matches_spec() {
        // RFC 7636 Appendix B test vector
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            pkce_s256_challenge(verifier),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn start_pkce_builds_valid_authorize_url_and_store_uses_0600() {
        let prof = find_oauth_profile("openai").expect("openai-codex profile");
        let sess = start_pkce_session(prof, None, None).expect("pkce");
        assert!(sess.authorize_url.contains("code_challenge_method=S256"));
        assert!(sess.authorize_url.contains(&sess.code_challenge));

        let dir = std::env::temp_dir().join(format!("pc-oauth-store-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut store = OAuthTokenStore::default();
        store
            .upsert(
                "openai",
                StoredOAuthToken {
                    access_token: "oauth-secret-access-9999".to_owned(),
                    refresh_token: Some("oauth-secret-refresh-8888".to_owned()),
                    token_type: "Bearer".to_owned(),
                    expires_at_unix: Some(now_unix() + 3600),
                    account_hint: Some("user@example.com".to_owned()),
                    token_url: None,
                    client_id: None,
                },
                &dir,
            )
            .expect("save");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(OAuthTokenStore::path(&dir))
                .expect("meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        let reloaded = OAuthTokenStore::load(&dir).expect("reload");
        let tok = reloaded.get("openai-codex").expect("token");
        assert!(!tok.is_expired());
        let summary = tok.safe_summary().to_string();
        assert!(!summary.contains("oauth-secret-access-9999"));
        assert!(!summary.contains("oauth-secret-refresh-8888"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn token_store_cas_only_writes_when_expected_matches() {
        // D16 regression: a refresh that lost the race must not
        // overwrite the winner's token.
        let dir = std::env::temp_dir().join(format!("pc-oauth-cas-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let tok = |access: &str| StoredOAuthToken {
            access_token: access.to_owned(),
            refresh_token: None,
            token_type: "Bearer".into(),
            expires_at_unix: Some(now_unix() + 3600),
            account_hint: None,
            token_url: None,
            client_id: None,
        };
        let mut store = OAuthTokenStore::default();
        store.upsert("openai", tok("access-A"), &dir).expect("seed");
        assert!(OAuthTokenStore::lock_path(&dir).exists());
        // Winner refreshes A -> B.
        assert!(
            store
                .cas_upsert("openai", Some("access-A"), tok("access-B"), &dir)
                .expect("cas winner")
        );
        // Loser still expects A: CAS refuses, disk keeps B.
        assert!(
            !store
                .cas_upsert("openai", Some("access-A"), tok("access-C"), &dir)
                .expect("cas loser")
        );
        let reloaded = OAuthTokenStore::load(&dir).expect("reload");
        assert_eq!(
            reloaded.get("openai-codex").expect("token").access_token,
            "access-B"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oauth_debug_redacts_session_and_token_secrets() {
        // D13 regression for OAuth types.
        let token = StoredOAuthToken {
            access_token: "access-secret-101".into(),
            refresh_token: Some("refresh-secret-202".into()),
            token_type: "Bearer".into(),
            expires_at_unix: None,
            account_hint: None,
            token_url: None,
            client_id: None,
        };
        let dbg = format!("{token:?}");
        assert!(!dbg.contains("access-secret-101"), "{dbg}");
        assert!(!dbg.contains("refresh-secret-202"), "{dbg}");
        let mut store = OAuthTokenStore::default();
        store.tokens.insert("openai-codex".into(), token);
        assert!(!format!("{store:?}").contains("access-secret-101"));
        let session = PkceSession {
            provider_id: "openai-codex".into(),
            state: "state-secret-303".into(),
            code_verifier: "verifier-secret-404".into(),
            code_challenge: "challenge".into(),
            authorize_url: "https://example.invalid/auth".into(),
            redirect_uri: "http://localhost/cb".into(),
        };
        let dbg = format!("{session:?}");
        assert!(!dbg.contains("state-secret-303"), "{dbg}");
        assert!(!dbg.contains("verifier-secret-404"), "{dbg}");
    }

    #[test]
    fn pkce_sessions_are_unique_per_call() {
        // Ring-backed randomness: two sessions never share a
        // verifier/state (the old time+PID fallback could collide
        // within one clock tick on non-Unix).
        let prof = find_oauth_profile("openai").expect("profile");
        let a = start_pkce_session(prof, None, None).expect("a");
        let b = start_pkce_session(prof, None, None).expect("b");
        assert_ne!(a.state, b.state);
        assert_ne!(a.code_verifier, b.code_verifier);
        assert_eq!(a.code_challenge, pkce_s256_challenge(&a.code_verifier));
    }
}
