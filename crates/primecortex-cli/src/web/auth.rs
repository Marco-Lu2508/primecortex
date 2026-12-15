//! Opt-in Web Authentication, `HttpOnly` Session Cookies, Local Password Auth,
//! Native Pure-Rust OIDC/SSO (Discovery + Authorization Code + PKCE S256 + JWKS
//! RS256/ES256 ID-Token Verification via `ring`) and Trusted-Reverse-Proxy SSO.
//!
//! **Solo-First Contract:** When none of `PRIMECORTEX_WEB_TOKEN`,
//! `PRIMECORTEX_ADMIN_USER`/`PRIMECORTEX_ADMIN_PASSWORD_HASH`,
//! `PRIMECORTEX_OIDC_ISSUER`, or `PRIMECORTEX_TRUSTED_PROXY_HEADER` is set,
//! authentication stays disabled (`auth_required = false`) with zero overhead
//! and zero login friction for local solo use.

use std::collections::HashMap;
use std::net::IpAddr;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use ring::pbkdf2;
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{
    ECDSA_P256_SHA256_FIXED, RSA_PKCS1_2048_8192_SHA256, RsaPublicKeyComponents, UnparsedPublicKey,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use super::{PeerAddr, WebState, constant_time_eq};

/// Session cookie name (`HttpOnly; SameSite=Lax; Path=/`).
pub const SESSION_COOKIE_NAME: &str = "pc_session";
/// OIDC state binding cookie name (binds the PKCE flow to the browser).
pub const OIDC_STATE_COOKIE_NAME: &str = "pc_oidc_state";
/// Session lifetime (12 hours; rotated on every login).
const SESSION_TTL: Duration = Duration::from_secs(12 * 3_600);
/// Pending OIDC PKCE state TTL (10 minutes).
const OIDC_STATE_TTL: Duration = Duration::from_secs(600);
/// Step-up freshness window for privileged actions (5 minutes).
const STEP_UP_TTL: Duration = Duration::from_secs(300);
/// OWASP-recommended PBKDF2-HMAC-SHA256 iteration count.
const PBKDF2_ITERATIONS: u32 = 600_000;
/// Well-formed PBKDF2 hash of an unguessable throwaway value (16 zero
/// salt bytes, 32 zero derived bytes): verifying against it costs the
/// same PBKDF2 work as a real hash, so unknown-user logins take the
/// same time as wrong-password logins.
pub(crate) const DUMMY_PASSWORD_HASH: &str =
    "$pbkdf2-sha256$i=600000$AAAAAAAAAAAAAAAAAAAAAA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

/// Authenticated user identity stored in a web session or extracted from SSO.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthUser {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    pub method: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<String>,
}

#[derive(Debug, Clone)]
struct WebSession {
    user: AuthUser,
    expires_at: Instant,
}

#[derive(Debug, Clone)]
struct PendingOidcState {
    code_verifier: String,
    nonce: String,
    created_at: Instant,
    /// Random binding value mirrored into the `pc_oidc_state` cookie;
    /// the callback must present it (browser-bound state).
    browser_binding: String,
}

/// Optional local username + PBKDF2-HMAC-SHA256 password hash config.
#[derive(Debug, Clone)]
pub struct PasswordAuthConfig {
    pub username: String,
    pub password_hash: String,
}

/// Optional native OIDC / SSO configuration.
#[derive(Debug, Clone)]
pub struct OidcConfig {
    pub issuer: String,
    pub client_id: String,
    pub client_secret: Option<String>,
    pub redirect_uri: String,
    pub provider_name: String,
    pub scopes: String,
    pub allowed_emails: Vec<String>,
    pub allowed_groups: Vec<String>,
}

/// Optional trusted reverse-proxy SSO header configuration.
#[derive(Debug, Clone)]
pub struct TrustedProxyConfig {
    pub header_name: String,
    pub allowed_cidrs: Vec<CidrRange>,
    /// Shared secret the proxy must present in
    /// `x-primecortex-proxy-secret` (constant-time compared). Without
    /// it the identity header is never trusted.
    pub secret: Option<String>,
}

/// Simple IPv4/IPv6 CIDR matcher (zero extra dependencies).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CidrRange {
    pub network: IpAddr,
    pub prefix_len: u8,
}

impl CidrRange {
    /// Parse `"127.0.0.0/8"`, `"::1/128"`, or a bare IP `"10.0.0.1"`.
    pub fn parse(s: &str) -> Option<Self> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some((ip_s, pfx_s)) = trimmed.split_once('/') {
            let ip: IpAddr = ip_s.trim().parse().ok()?;
            let max = match ip {
                IpAddr::V4(_) => 32,
                IpAddr::V6(_) => 128,
            };
            let pfx: u8 = pfx_s.trim().parse().ok()?;
            if pfx > max {
                return None;
            }
            Some(Self {
                network: ip,
                prefix_len: pfx,
            })
        } else {
            let ip: IpAddr = trimmed.parse().ok()?;
            let pfx = match ip {
                IpAddr::V4(_) => 32,
                IpAddr::V6(_) => 128,
            };
            Some(Self {
                network: ip,
                prefix_len: pfx,
            })
        }
    }

    /// Whether `ip` falls inside this CIDR range.
    #[must_use]
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.network, ip) {
            (IpAddr::V4(net), IpAddr::V4(addr)) => {
                if self.prefix_len == 0 {
                    return true;
                }
                let mask = !0u32 << (32 - self.prefix_len);
                (u32::from(net) & mask) == (u32::from(addr) & mask)
            }
            (IpAddr::V6(net), IpAddr::V6(addr)) => {
                if self.prefix_len == 0 {
                    return true;
                }
                let mask = !0u128 << (128 - self.prefix_len);
                (u128::from(net) & mask) == (u128::from(addr) & mask)
            }
            _ => false,
        }
    }
}

/// Runtime authentication manager attached to [`WebState`].
pub struct AuthManager {
    pub password: Option<PasswordAuthConfig>,
    pub oidc: Option<OidcConfig>,
    pub trusted_proxy: Option<TrustedProxyConfig>,
    sessions: Mutex<HashMap<String, WebSession>>,
    oidc_states: Mutex<HashMap<String, PendingOidcState>>,
    discovery_cache: Mutex<Option<OidcDiscoveryDoc>>,
    jwks_cache: Mutex<Option<(Instant, JwksDoc)>>,
    jwks_last_fetch: Mutex<Option<Instant>>,
    step_ups: Mutex<HashMap<String, Instant>>,
    login_limiter: super::ratelimit::IpRateLimiter,
    http: reqwest::Client,
}

impl AuthManager {
    /// Empty solo-first auth manager (no password, no OIDC, no proxy SSO).
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            password: None,
            oidc: None,
            trusted_proxy: None,
            sessions: Mutex::new(HashMap::new()),
            oidc_states: Mutex::new(HashMap::new()),
            discovery_cache: Mutex::new(None),
            jwks_cache: Mutex::new(None),
            jwks_last_fetch: Mutex::new(None),
            step_ups: Mutex::new(HashMap::new()),
            login_limiter: super::ratelimit::IpRateLimiter::new(),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(15))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new()),
        }
    }

    /// Construct from `PRIMECORTEX_*` environment variables (opt-in; solo-first).
    #[must_use]
    pub fn from_env() -> Self {
        let mut mgr = Self::disabled();
        let admin_user = env_nonempty("PRIMECORTEX_ADMIN_USER");
        let admin_hash = env_nonempty("PRIMECORTEX_ADMIN_PASSWORD_HASH");
        if let (Some(username), Some(password_hash)) = (admin_user, admin_hash) {
            mgr.password = Some(PasswordAuthConfig {
                username,
                password_hash,
            });
        }
        if let (Some(issuer), Some(client_id), Some(redirect_uri)) = (
            env_nonempty("PRIMECORTEX_OIDC_ISSUER"),
            env_nonempty("PRIMECORTEX_OIDC_CLIENT_ID"),
            env_nonempty("PRIMECORTEX_OIDC_REDIRECT_URI"),
        ) {
            let provider_name =
                env_nonempty("PRIMECORTEX_OIDC_PROVIDER_NAME").unwrap_or_else(|| "SSO".to_owned());
            let scopes = env_nonempty("PRIMECORTEX_OIDC_SCOPES")
                .unwrap_or_else(|| "openid profile email".to_owned());
            mgr.oidc = Some(OidcConfig {
                issuer: issuer.trim_end_matches('/').to_owned(),
                client_id,
                client_secret: env_nonempty("PRIMECORTEX_OIDC_CLIENT_SECRET"),
                redirect_uri,
                provider_name,
                scopes,
                allowed_emails: parse_csv_env("PRIMECORTEX_OIDC_ALLOWED_EMAILS"),
                allowed_groups: parse_csv_env("PRIMECORTEX_OIDC_ALLOWED_GROUPS"),
            });
        }
        if let Some(header_name) = env_nonempty("PRIMECORTEX_TRUSTED_PROXY_HEADER") {
            let raw_cidrs = env_nonempty("PRIMECORTEX_TRUSTED_PROXY_CIDRS")
                .unwrap_or_else(|| "127.0.0.0/8,::1/128".to_owned());
            let allowed_cidrs = raw_cidrs.split(',').filter_map(CidrRange::parse).collect();
            mgr.trusted_proxy = Some(TrustedProxyConfig {
                header_name,
                allowed_cidrs,
                secret: env_nonempty("PRIMECORTEX_TRUSTED_PROXY_SECRET"),
            });
        }
        mgr
    }

    /// True if any authentication method (including `token` on `WebState`) is enabled.
    #[must_use]
    pub fn is_auth_required(&self, web_token: Option<&str>) -> bool {
        web_token.is_some()
            || self.password.is_some()
            || self.oidc.is_some()
            || self.trusted_proxy.is_some()
    }

    /// Mint a fresh cryptographically random session token and store the session.
    pub async fn create_session(&self, user: AuthUser) -> String {
        let sid = random_urlsafe_token(32);
        let now = Instant::now();
        let mut map = self.sessions.lock().await;
        map.retain(|_, s| s.expires_at > now);
        map.insert(
            sid.clone(),
            WebSession {
                user,
                expires_at: now + SESSION_TTL,
            },
        );
        sid
    }

    /// Look up a session by cookie value. Returns `None` if missing or expired.
    pub async fn get_session(&self, sid: &str) -> Option<AuthUser> {
        let now = Instant::now();
        let mut map = self.sessions.lock().await;
        if let Some(s) = map.get(sid) {
            if s.expires_at > now {
                return Some(s.user.clone());
            }
            map.remove(sid);
        }
        None
    }

    /// Remove an active session on logout.
    pub async fn delete_session(&self, sid: &str) {
        self.sessions.lock().await.remove(sid);
    }

    /// Validate a session cookie from HTTP headers.
    pub async fn user_from_cookie_header(&self, headers: &HeaderMap) -> Option<AuthUser> {
        let sid = extract_cookie(headers, SESSION_COOKIE_NAME)?;
        self.get_session(&sid).await
    }

    /// Validate optional trusted reverse-proxy SSO header against `peer_ip`.
    /// The proxy must additionally present the shared secret
    /// (`PRIMECORTEX_TRUSTED_PROXY_SECRET`) in `x-primecortex-proxy-secret`;
    /// without a configured secret the header is never trusted.
    /// When `peer_ip` is unknown (e.g. unit test `oneshot`), only loopback headers
    /// without a remote peer are rejected unless `peer_ip` matches `allowed_cidrs`.
    #[must_use]
    pub fn user_from_trusted_proxy(
        &self,
        headers: &HeaderMap,
        peer_ip: Option<IpAddr>,
    ) -> Option<AuthUser> {
        let cfg = self.trusted_proxy.as_ref()?;
        let secret = cfg.secret.as_deref()?;
        let ip = peer_ip?;
        if !cfg.allowed_cidrs.iter().any(|c| c.contains(ip)) {
            return None;
        }
        let presented = headers
            .get("x-primecortex-proxy-secret")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)?;
        if !constant_time_eq(presented.as_bytes(), secret.as_bytes()) {
            return None;
        }
        let val = headers
            .get(cfg.header_name.as_str())
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|v| !v.is_empty())?;
        let email = val.contains('@').then(|| val.to_owned());
        Some(AuthUser {
            id: val.to_owned(),
            name: val.to_owned(),
            email,
            method: "trusted_proxy".to_owned(),
            groups: Vec::new(),
        })
    }

    /// Record a fresh step-up (re-auth) for `user_id` (5 min window).
    pub async fn record_step_up(&self, user_id: &str) {
        let now = Instant::now();
        let mut map = self.step_ups.lock().await;
        map.retain(|_, t| now.duration_since(*t) < STEP_UP_TTL);
        map.insert(user_id.to_owned(), now);
    }

    /// Whether `user_id` step-up-authenticated within the last 5 minutes.
    pub async fn step_up_fresh(&self, user_id: &str) -> bool {
        let mut map = self.step_ups.lock().await;
        let now = Instant::now();
        map.retain(|_, t| now.duration_since(*t) < STEP_UP_TTL);
        map.contains_key(user_id)
    }

    /// Whether login attempts for `key` (peer IP) are locked out.
    pub async fn login_limited(&self, key: &str) -> bool {
        self.login_limiter.is_locked(key).await
    }

    /// Record a failed login attempt for `key`.
    pub async fn record_login_failure(&self, key: &str) {
        self.login_limiter.record_failure(key).await;
    }

    /// Clear login failure state for `key` after a successful login.
    pub async fn record_login_success(&self, key: &str) {
        self.login_limiter.record_success(key).await;
    }

    /// Fetch and cache the OIDC discovery document (`/.well-known/openid-configuration`).
    async fn oidc_discovery(&self, cfg: &OidcConfig) -> Result<OidcDiscoveryDoc, String> {
        if let Some(cached) = self.discovery_cache.lock().await.clone() {
            return Ok(cached);
        }
        let url = format!("{}/.well-known/openid-configuration", cfg.issuer);
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .map_err(|e| format!("OIDC discovery failed ({url}): {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("OIDC discovery HTTP {}", resp.status().as_u16()));
        }
        let doc: OidcDiscoveryDoc = resp
            .json()
            .await
            .map_err(|e| format!("OIDC discovery parse error: {e}"))?;
        *self.discovery_cache.lock().await = Some(doc.clone());
        Ok(doc)
    }

    /// Fetch and cache JWKS keys (10-minute TTL; force refresh on unknown
    /// `kid` is throttled to one fetch per 60 s so a stream of bad tokens
    /// cannot turn the IdP into an amplifier).
    async fn oidc_jwks(&self, jwks_uri: &str, force_refresh: bool) -> Result<JwksDoc, String> {
        if !force_refresh
            && let Some((ts, doc)) = self.jwks_cache.lock().await.as_ref()
            && ts.elapsed() < Duration::from_secs(600)
        {
            return Ok(doc.clone());
        }
        if force_refresh
            && let Some(last) = *self.jwks_last_fetch.lock().await
            && last.elapsed() < Duration::from_secs(60)
        {
            return match self.jwks_cache.lock().await.as_ref() {
                Some((_, doc)) => Ok(doc.clone()),
                None => Err("OIDC JWKS refresh throttled (retry shortly)".to_owned()),
            };
        }
        let resp = self
            .http
            .get(jwks_uri)
            .send()
            .await
            .map_err(|e| format!("OIDC JWKS fetch failed ({jwks_uri}): {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("OIDC JWKS HTTP {}", resp.status().as_u16()));
        }
        let doc: JwksDoc = resp
            .json()
            .await
            .map_err(|e| format!("OIDC JWKS parse error: {e}"))?;
        *self.jwks_cache.lock().await = Some((Instant::now(), doc.clone()));
        *self.jwks_last_fetch.lock().await = Some(Instant::now());
        Ok(doc)
    }
}

#[derive(Debug, Clone, Deserialize)]
struct OidcDiscoveryDoc {
    authorization_endpoint: String,
    token_endpoint: String,
    jwks_uri: String,
    #[serde(default)]
    issuer: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct JwksDoc {
    pub keys: Vec<JwkKey>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct JwkKey {
    pub kty: String,
    #[serde(default)]
    pub kid: Option<String>,
    #[serde(default)]
    pub alg: Option<String>,
    #[serde(default)]
    pub n: Option<String>,
    #[serde(default)]
    pub e: Option<String>,
    #[serde(default)]
    pub crv: Option<String>,
    #[serde(default)]
    pub x: Option<String>,
    #[serde(default)]
    pub y: Option<String>,
}

/// Hash a password with PBKDF2-HMAC-SHA256 (`ring`, 600,000 iterations, 16-byte random salt).
/// Output format: `$pbkdf2-sha256$i=600000$<base64url-salt>$<base64url-dk>`.
pub fn hash_password(password: &str) -> Result<String, String> {
    if password.is_empty() {
        return Err("password must not be empty".to_owned());
    }
    let rng = SystemRandom::new();
    let mut salt = [0u8; 16];
    rng.fill(&mut salt)
        .map_err(|_| "CSPRNG failure generating password salt".to_owned())?;
    let mut dk = [0u8; 32];
    let iters = NonZeroU32::new(PBKDF2_ITERATIONS).ok_or_else(|| "bad iterations".to_owned())?;
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        iters,
        &salt,
        password.as_bytes(),
        &mut dk,
    );
    Ok(format!(
        "$pbkdf2-sha256$i={PBKDF2_ITERATIONS}${}${}",
        b64url_encode(&salt),
        b64url_encode(&dk)
    ))
}

/// Constant-time verification of a password against a `$pbkdf2-sha256$i=...$<salt>$<dk>` hash.
#[must_use]
pub fn verify_password(password: &str, encoded_hash: &str) -> bool {
    let parts: Vec<&str> = encoded_hash.trim().split('$').collect();
    if parts.len() != 5 || !parts[0].is_empty() || parts[1] != "pbkdf2-sha256" {
        return false;
    }
    let Some(iters_str) = parts[2].strip_prefix("i=") else {
        return false;
    };
    let Ok(iters_raw) = iters_str.parse::<u32>() else {
        return false;
    };
    let Some(iters) = NonZeroU32::new(iters_raw) else {
        return false;
    };
    let (Some(salt), Some(expected_dk)) = (b64url_decode(parts[3]), b64url_decode(parts[4])) else {
        return false;
    };
    if salt.len() < 8 || expected_dk.len() != 32 {
        return false;
    }
    pbkdf2::verify(
        pbkdf2::PBKDF2_HMAC_SHA256,
        iters,
        &salt,
        password.as_bytes(),
        &expected_dk,
    )
    .is_ok()
}

/// Compute PKCE S256 `code_challenge = BASE64URL(SHA256(code_verifier))`.
#[must_use]
pub fn pkce_s256_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    b64url_encode(&digest)
}

/// Verify a JWT ID Token (RS256 or ES256) against a JWKS document, plus standard
/// OIDC claim checks (`iss`, `aud`, `exp`, `nonce`). Returns the decoded claims JSON.
pub fn verify_oidc_id_token(
    id_token: &str,
    jwks: &JwksDoc,
    expected_issuer: &str,
    expected_client_id: &str,
    expected_nonce: &str,
    now_unix: u64,
) -> Result<serde_json::Value, String> {
    let parts: Vec<&str> = id_token.split('.').collect();
    if parts.len() != 3 {
        return Err("invalid JWT format (expected 3 dot-separated segments)".to_owned());
    }
    let header_bytes =
        b64url_decode(parts[0]).ok_or_else(|| "invalid JWT header base64url".to_owned())?;
    let payload_bytes =
        b64url_decode(parts[1]).ok_or_else(|| "invalid JWT payload base64url".to_owned())?;
    let sig_bytes =
        b64url_decode(parts[2]).ok_or_else(|| "invalid JWT signature base64url".to_owned())?;

    let header_val: serde_json::Value = serde_json::from_slice(&header_bytes)
        .map_err(|e| format!("invalid JWT header json: {e}"))?;
    let claims: serde_json::Value = serde_json::from_slice(&payload_bytes)
        .map_err(|e| format!("invalid JWT payload json: {e}"))?;

    let alg = header_val
        .get("alg")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "JWT header missing alg".to_owned())?;
    let kid = header_val.get("kid").and_then(|v| v.as_str());
    let signing_input = format!("{}.{}", parts[0], parts[1]);

    // Select candidate JWKs matching kid (if present) or all keys of matching kty.
    let candidates: Vec<&JwkKey> = jwks
        .keys
        .iter()
        .filter(|k| kid.is_none() || k.kid.as_deref() == kid)
        .collect();
    if candidates.is_empty() {
        return Err(format!("no matching JWK found for kid={kid:?}"));
    }

    let mut verified = false;
    for key in candidates {
        match (alg, key.kty.as_str()) {
            ("RS256", "RSA") => {
                if let (Some(n_s), Some(e_s)) = (key.n.as_deref(), key.e.as_deref())
                    && let (Some(n), Some(e)) = (b64url_decode(n_s), b64url_decode(e_s))
                {
                    let pubkey = RsaPublicKeyComponents { n, e };
                    if pubkey
                        .verify(
                            &RSA_PKCS1_2048_8192_SHA256,
                            signing_input.as_bytes(),
                            &sig_bytes,
                        )
                        .is_ok()
                    {
                        verified = true;
                        break;
                    }
                }
            }
            ("ES256", "EC") => {
                if key.crv.as_deref() == Some("P-256")
                    && let (Some(x_s), Some(y_s)) = (key.x.as_deref(), key.y.as_deref())
                    && let (Some(x), Some(y)) = (b64url_decode(x_s), b64url_decode(y_s))
                    && x.len() == 32
                    && y.len() == 32
                {
                    let mut uncompressed = Vec::with_capacity(65);
                    uncompressed.push(0x04);
                    uncompressed.extend_from_slice(&x);
                    uncompressed.extend_from_slice(&y);
                    let pubkey = UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, uncompressed);
                    if pubkey.verify(signing_input.as_bytes(), &sig_bytes).is_ok() {
                        verified = true;
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    if !verified {
        return Err(format!(
            "OIDC ID token signature verification failed (alg={alg}, kid={kid:?})"
        ));
    }

    // Standard OIDC claim verification (iss, aud, exp, nonce).
    let iss = claims
        .get("iss")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .trim_end_matches('/');
    if iss != expected_issuer.trim_end_matches('/') {
        return Err(format!(
            "OIDC issuer mismatch: got {iss:?}, expected {:?}",
            expected_issuer.trim_end_matches('/')
        ));
    }
    let aud_ok = match claims.get("aud") {
        Some(serde_json::Value::String(a)) => a == expected_client_id,
        Some(serde_json::Value::Array(arr)) => {
            arr.iter().any(|v| v.as_str() == Some(expected_client_id))
        }
        _ => false,
    };
    if !aud_ok {
        return Err("OIDC audience (`aud`) does not contain client_id".to_owned());
    }
    let exp = claims
        .get("exp")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| "OIDC token missing numeric `exp` claim".to_owned())?;
    // Allow 60 seconds clock skew.
    if now_unix > exp.saturating_add(60) {
        return Err("OIDC ID token has expired".to_owned());
    }
    if let Some(nbf) = claims.get("nbf").and_then(|v| v.as_u64())
        && now_unix.saturating_add(60) < nbf
    {
        return Err("OIDC ID token is not yet valid (`nbf`)".to_owned());
    }
    let nonce = claims
        .get("nonce")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    if !constant_time_eq(nonce.as_bytes(), expected_nonce.as_bytes()) {
        return Err("OIDC nonce mismatch".to_owned());
    }

    Ok(claims)
}

/// Check optional email and group allowlists against verified OIDC claims.
pub fn check_oidc_allowlists(
    cfg: &OidcConfig,
    claims: &serde_json::Value,
) -> Result<AuthUser, String> {
    let sub = claims
        .get("sub")
        .and_then(|v| v.as_str())
        .unwrap_or("oidc-user")
        .to_owned();
    let email = claims
        .get("email")
        .or_else(|| claims.get("preferred_username"))
        .or_else(|| claims.get("upn"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let name = claims
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| email.clone())
        .unwrap_or_else(|| sub.clone());
    let groups: Vec<String> = claims
        .get("groups")
        .or_else(|| claims.get("roles"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default();

    if !cfg.allowed_emails.is_empty() {
        let email_ok = email.as_deref().is_some_and(|e| {
            cfg.allowed_emails
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(e))
        });
        if !email_ok {
            return Err("your account email is not in PRIMECORTEX_OIDC_ALLOWED_EMAILS".to_owned());
        }
    }
    if !cfg.allowed_groups.is_empty() {
        let group_ok = groups.iter().any(|g| {
            cfg.allowed_groups
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(g))
        });
        if !group_ok {
            return Err("your account is not in PRIMECORTEX_OIDC_ALLOWED_GROUPS".to_owned());
        }
    }

    Ok(AuthUser {
        id: sub,
        name,
        email,
        method: "oidc".to_owned(),
        groups,
    })
}

/// Whether cookies must carry `Secure`: server configuration only —
/// `PRIMECORTEX_WEB_SECURE_COOKIES=1` or an https
/// `PRIMECORTEX_WEB_PUBLIC_URL`. Never derived from the spoofable
/// `x-forwarded-proto` request header.
#[must_use]
pub fn secure_cookies_enabled() -> bool {
    std::env::var("PRIMECORTEX_WEB_SECURE_COOKIES").as_deref() == Ok("1")
        || std::env::var("PRIMECORTEX_WEB_PUBLIC_URL")
            .is_ok_and(|u| u.trim_start().starts_with("https://"))
}

/// Build `Set-Cookie` header value for an `HttpOnly` session cookie.
#[must_use]
pub fn build_session_cookie(sid: &str, secure: bool) -> String {
    let mut cookie = format!(
        "{SESSION_COOKIE_NAME}={sid}; Path=/; HttpOnly; SameSite=Lax; Max-Age={}",
        SESSION_TTL.as_secs()
    );
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

/// Build `Set-Cookie` header value that immediately expires the session cookie.
#[must_use]
pub fn build_clear_cookie(secure: bool) -> String {
    let mut cookie = format!("{SESSION_COOKIE_NAME}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0");
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

/// Build the OIDC state-binding cookie (`pc_oidc_state`, 10 min).
#[must_use]
pub fn build_oidc_state_cookie(binding: &str, secure: bool) -> String {
    let mut cookie = format!(
        "{OIDC_STATE_COOKIE_NAME}={binding}; Path=/; HttpOnly; SameSite=Lax; Max-Age={}",
        OIDC_STATE_TTL.as_secs()
    );
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

/// Build the cookie value that clears the OIDC state binding.
#[must_use]
pub fn build_clear_oidc_state_cookie(secure: bool) -> String {
    let mut cookie =
        format!("{OIDC_STATE_COOKIE_NAME}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0");
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

/// Extract a named cookie from the `Cookie` header.
#[must_use]
pub fn extract_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    for val in headers.get_all(header::COOKIE) {
        let Ok(raw) = val.to_str() else {
            continue;
        };
        for pair in raw.split(';') {
            let trimmed = pair.trim();
            if let Some((k, v)) = trimmed.split_once('=')
                && k.trim() == name
            {
                let v = v.trim();
                if !v.is_empty() {
                    return Some(v.to_owned());
                }
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Public HTTP Handlers (`/api/auth/me`, `/login`, `/logout`, `/oidc/*`)
// ---------------------------------------------------------------------------

/// `GET /api/auth/me` — public status endpoint so the Web UI knows whether to
/// show the login overlay, which login methods are active, and who is signed in.
pub async fn auth_me_handler(
    State(state): State<Arc<WebState>>,
    headers: HeaderMap,
) -> Json<serde_json::Value> {
    let auth_required = state.auth.is_auth_required(state.token.as_deref());
    let mut user: Option<AuthUser> = state.auth.user_from_cookie_header(&headers).await;
    if user.is_none()
        && let Some(expected) = state.token.as_deref()
        && super::token_matches(&headers, expected)
    {
        user = Some(AuthUser {
            id: "token".to_owned(),
            name: "Admin (Token)".to_owned(),
            email: None,
            method: "token".to_owned(),
            groups: Vec::new(),
        });
    }
    let authenticated = !auth_required || user.is_some();
    Json(serde_json::json!({
        "auth_required": auth_required,
        "authenticated": authenticated,
        "user": user,
        "methods": {
            "token": state.token.is_some(),
            "password": state.auth.password.is_some(),
            "oidc": state.auth.oidc.is_some(),
            "oidc_provider_name": state.auth.oidc.as_ref().map(|c| c.provider_name.as_str()).unwrap_or("SSO"),
            "trusted_proxy": state.auth.trusted_proxy.is_some(),
        }
    }))
}

#[derive(Debug, Deserialize)]
pub struct LoginPayload {
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
}

/// `POST /api/auth/login` — authenticates via `PRIMECORTEX_WEB_TOKEN` or
/// `PRIMECORTEX_ADMIN_USER` + `PRIMECORTEX_ADMIN_PASSWORD_HASH` and issues an
/// `HttpOnly; SameSite=Lax` session cookie. Per-IP rate-limited
/// (10 failures = lockout with exponential backoff); the password
/// PBKDF2 always runs (dummy hash for unknown users) so response
/// timing does not reveal whether the username exists; any previous
/// session cookie is revoked (rotation).
pub async fn auth_login_handler(
    State(state): State<Arc<WebState>>,
    peer: PeerAddr,
    headers: HeaderMap,
    Json(payload): Json<LoginPayload>,
) -> Response {
    let peer_key = peer
        .0
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| "unknown".to_owned());
    if state.auth.login_limited(&peer_key).await {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(serde_json::json!({
                "ok": false,
                "error": "too many failed login attempts — retry later"
            })),
        )
            .into_response();
    }
    let mut authed_user: Option<AuthUser> = None;

    // 1. Token login
    if let (Some(expected), Some(provided)) = (
        state.token.as_deref(),
        payload
            .token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    ) && constant_time_eq(provided.as_bytes(), expected.as_bytes())
    {
        authed_user = Some(AuthUser {
            id: "token".to_owned(),
            name: "Admin".to_owned(),
            email: None,
            method: "token".to_owned(),
            groups: Vec::new(),
        });
    }

    // 2. Local username + PBKDF2-HMAC-SHA256 password login. The
    //    username compare never short-circuits the PBKDF2 verify, and
    //    unknown users verify against a dummy hash (equal work).
    if authed_user.is_none()
        && let Some(pass_in) = payload.password.as_deref()
    {
        match state.auth.password.as_ref() {
            Some(cfg) => {
                let user_in = payload
                    .username
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or_default();
                let user_ok = constant_time_eq(user_in.as_bytes(), cfg.username.as_bytes());
                let pass_ok = verify_password(pass_in, &cfg.password_hash);
                if user_ok && pass_ok {
                    authed_user = Some(AuthUser {
                        id: cfg.username.clone(),
                        name: cfg.username.clone(),
                        email: None,
                        method: "password".to_owned(),
                        groups: Vec::new(),
                    });
                }
            }
            None => {
                let _ = verify_password(pass_in, DUMMY_PASSWORD_HASH);
            }
        }
    }

    let Some(user) = authed_user else {
        state.auth.record_login_failure(&peer_key).await;
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({
                "ok": false,
                "error": "Ungültige Anmeldedaten"
            })),
        )
            .into_response();
    };
    state.auth.record_login_success(&peer_key).await;

    // Rotation: revoke any pre-login session carried by this browser.
    if let Some(old_sid) = extract_cookie(&headers, SESSION_COOKIE_NAME) {
        state.auth.delete_session(&old_sid).await;
    }
    let sid = state.auth.create_session(user.clone()).await;
    let cookie = build_session_cookie(&sid, secure_cookies_enabled());
    let mut resp = Json(serde_json::json!({
        "ok": true,
        "authenticated": true,
        "user": user,
    }))
    .into_response();
    if let Ok(hv) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().append(header::SET_COOKIE, hv);
    }
    resp
}

#[derive(Debug, Deserialize)]
pub struct StepUpPayload {
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
}

/// `POST /api/auth/step-up` — fresh re-authentication for privileged
/// actions (enabling `full_auto`, provider `base_url` changes, MCP
/// stdio commands). Succeeds with the global token or the local
/// admin password; the resulting 5-minute freshness window is keyed
/// by the acting user id and recorded in the audit log. Rate-limited
/// per peer IP like login.
pub async fn auth_step_up_handler(
    State(state): State<Arc<WebState>>,
    peer: PeerAddr,
    headers: HeaderMap,
    Json(payload): Json<StepUpPayload>,
) -> Response {
    let peer_ip = peer.0;
    let peer_key = peer_ip
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| "unknown".to_owned());
    let limiter_key = format!("stepup:{peer_key}");
    if state.auth.login_limited(&limiter_key).await {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(serde_json::json!({"ok": false, "error": "too many failed step-up attempts — retry later"})),
        )
            .into_response();
    }
    let mut credential_id: Option<String> = None;
    if let (Some(expected), Some(provided)) = (
        state.token.as_deref(),
        payload
            .token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    ) && constant_time_eq(provided.as_bytes(), expected.as_bytes())
    {
        credential_id = Some("token".to_owned());
    }
    if credential_id.is_none()
        && let Some(pass_in) = payload.password.as_deref()
    {
        match state.auth.password.as_ref() {
            Some(cfg) => {
                if verify_password(pass_in, &cfg.password_hash) {
                    credential_id = Some(cfg.username.clone());
                }
            }
            None => {
                let _ = verify_password(pass_in, DUMMY_PASSWORD_HASH);
            }
        }
    }
    let Some(cred_id) = credential_id else {
        state.auth.record_login_failure(&limiter_key).await;
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"ok": false, "error": "step-up authentication failed"})),
        )
            .into_response();
    };
    state.auth.record_login_success(&limiter_key).await;
    let uid = super::current_user_id(&state, &headers, peer_ip)
        .await
        .unwrap_or(cred_id);
    state.auth.record_step_up(&uid).await;
    super::security::audit_web_event(&state, "step_up", &uid, "fresh re-authentication");
    Json(serde_json::json!({
        "ok": true,
        "user_id": uid,
        "step_up_expires_in_secs": STEP_UP_TTL.as_secs(),
    }))
    .into_response()
}

/// `POST /api/auth/logout` — revokes the active session and clears the cookie.
pub async fn auth_logout_handler(
    State(state): State<Arc<WebState>>,
    headers: HeaderMap,
) -> Response {
    if let Some(sid) = extract_cookie(&headers, SESSION_COOKIE_NAME) {
        state.auth.delete_session(&sid).await;
    }
    let clear = build_clear_cookie(secure_cookies_enabled());
    let mut resp = Json(serde_json::json!({ "ok": true })).into_response();
    if let Ok(hv) = HeaderValue::from_str(&clear) {
        resp.headers_mut().append(header::SET_COOKIE, hv);
    }
    resp
}

/// `GET /api/auth/oidc/start` — initiates Authorization Code + PKCE (S256) flow.
pub async fn auth_oidc_start_handler(State(state): State<Arc<WebState>>) -> Response {
    let Some(cfg) = state.auth.oidc.as_ref() else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "OIDC is not configured" })),
        )
            .into_response();
    };
    let doc = match state.auth.oidc_discovery(cfg).await {
        Ok(d) => d,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({ "error": e })),
            )
                .into_response();
        }
    };
    let state_tok = random_urlsafe_token(24);
    let nonce = random_urlsafe_token(24);
    let verifier = random_urlsafe_token(48);
    let challenge = pkce_s256_challenge(&verifier);
    let browser_binding = random_urlsafe_token(24);

    {
        let mut map = state.auth.oidc_states.lock().await;
        map.retain(|_, v| v.created_at.elapsed() < OIDC_STATE_TTL);
        map.insert(
            state_tok.clone(),
            PendingOidcState {
                code_verifier: verifier,
                nonce: nonce.clone(),
                created_at: Instant::now(),
                browser_binding: browser_binding.clone(),
            },
        );
    }

    let sep = if doc.authorization_endpoint.contains('?') {
        "&"
    } else {
        "?"
    };
    let redirect_url = format!(
        "{}{sep}response_type=code&client_id={}&redirect_uri={}&scope={}&state={}&nonce={}&code_challenge={}&code_challenge_method=S256",
        doc.authorization_endpoint,
        url_encode(&cfg.client_id),
        url_encode(&cfg.redirect_uri),
        url_encode(&cfg.scopes),
        url_encode(&state_tok),
        url_encode(&nonce),
        url_encode(&challenge),
    );
    // Bind the flow to this browser: the callback must present the
    // matching `pc_oidc_state` cookie.
    let mut resp = Redirect::temporary(&redirect_url).into_response();
    let binding_cookie = build_oidc_state_cookie(&browser_binding, secure_cookies_enabled());
    if let Ok(hv) = HeaderValue::from_str(&binding_cookie) {
        resp.headers_mut().append(header::SET_COOKIE, hv);
    }
    resp
}

#[derive(Debug, Deserialize)]
pub struct OidcCallbackQuery {
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub error_description: Option<String>,
}

/// `GET /api/auth/oidc/callback` — exchanges auth code + PKCE verifier, verifies
/// the ID token signature against JWKS (RS256/ES256) + `nonce`/`iss`/`aud`/`exp`
/// + optional email/group allowlists, and sets the `HttpOnly` session cookie.
pub async fn auth_oidc_callback_handler(
    State(state): State<Arc<WebState>>,
    headers: HeaderMap,
    Query(q): Query<OidcCallbackQuery>,
) -> Response {
    let Some(cfg) = state.auth.oidc.as_ref() else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "OIDC is not configured" })),
        )
            .into_response();
    };
    if let Some(err) = q.error {
        let desc = q.error_description.unwrap_or_default();
        return Redirect::temporary(&format!(
            "/?auth_error={}",
            url_encode(&format!("{err}: {desc}"))
        ))
        .into_response();
    }
    let (Some(code), Some(state_tok)) = (q.code, q.state) else {
        return Redirect::temporary("/?auth_error=missing_code_or_state").into_response();
    };
    let pending = {
        let mut map = state.auth.oidc_states.lock().await;
        map.retain(|_, v| v.created_at.elapsed() < OIDC_STATE_TTL);
        map.remove(&state_tok)
    };
    let Some(pending) = pending else {
        return Redirect::temporary("/?auth_error=invalid_or_expired_oidc_state").into_response();
    };
    // Browser binding: the callback must carry the `pc_oidc_state`
    // cookie issued by the start handler for this exact flow.
    let presented_binding = extract_cookie(&headers, OIDC_STATE_COOKIE_NAME).unwrap_or_default();
    if !constant_time_eq(
        presented_binding.as_bytes(),
        pending.browser_binding.as_bytes(),
    ) {
        return Redirect::temporary("/?auth_error=oidc_state_binding_mismatch").into_response();
    }
    let doc = match state.auth.oidc_discovery(cfg).await {
        Ok(d) => d,
        Err(e) => {
            return Redirect::temporary(&format!("/?auth_error={}", url_encode(&e)))
                .into_response();
        }
    };

    let mut form_fields: Vec<(&str, String)> = vec![
        ("grant_type", "authorization_code".to_owned()),
        ("code", code),
        ("redirect_uri", cfg.redirect_uri.clone()),
        ("client_id", cfg.client_id.clone()),
        ("code_verifier", pending.code_verifier),
    ];
    if let Some(secret) = cfg.client_secret.as_ref() {
        form_fields.push(("client_secret", secret.clone()));
    }
    let form_body: String = form_fields
        .iter()
        .map(|(k, v)| format!("{}={}", url_encode(k), url_encode(v)))
        .collect::<Vec<_>>()
        .join("&");

    let token_resp = match state
        .auth
        .http
        .post(&doc.token_endpoint)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::ACCEPT, "application/json")
        .body(form_body)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return Redirect::temporary(&format!(
                "/?auth_error={}",
                url_encode(&format!("token exchange failed: {e}"))
            ))
            .into_response();
        }
    };
    if !token_resp.status().is_success() {
        let st = token_resp.status().as_u16();
        return Redirect::temporary(&format!(
            "/?auth_error={}",
            url_encode(&format!("OIDC token endpoint HTTP {st}"))
        ))
        .into_response();
    }
    let token_json: serde_json::Value = match token_resp.json().await {
        Ok(v) => v,
        Err(e) => {
            return Redirect::temporary(&format!(
                "/?auth_error={}",
                url_encode(&format!("token JSON error: {e}"))
            ))
            .into_response();
        }
    };
    let Some(id_token) = token_json.get("id_token").and_then(|v| v.as_str()) else {
        return Redirect::temporary("/?auth_error=missing_id_token").into_response();
    };

    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let expected_iss = doc.issuer.as_deref().unwrap_or(&cfg.issuer);

    // Verify ID token against cached JWKS; if kid rotated, force-refresh once.
    let claims = match state.auth.oidc_jwks(&doc.jwks_uri, false).await {
        Ok(jwks) => match verify_oidc_id_token(
            id_token,
            &jwks,
            expected_iss,
            &cfg.client_id,
            &pending.nonce,
            now_unix,
        ) {
            Ok(c) => Ok(c),
            Err(_) => match state.auth.oidc_jwks(&doc.jwks_uri, true).await {
                Ok(fresh) => verify_oidc_id_token(
                    id_token,
                    &fresh,
                    expected_iss,
                    &cfg.client_id,
                    &pending.nonce,
                    now_unix,
                ),
                Err(e) => Err(e),
            },
        },
        Err(e) => Err(e),
    };
    let claims = match claims {
        Ok(c) => c,
        Err(e) => {
            return Redirect::temporary(&format!("/?auth_error={}", url_encode(&e)))
                .into_response();
        }
    };
    let user = match check_oidc_allowlists(cfg, &claims) {
        Ok(u) => u,
        Err(e) => {
            return Redirect::temporary(&format!("/?auth_error={}", url_encode(&e)))
                .into_response();
        }
    };

    // Rotation: revoke any pre-login session; clear the OIDC binding.
    if let Some(old_sid) = extract_cookie(&headers, SESSION_COOKIE_NAME) {
        state.auth.delete_session(&old_sid).await;
    }
    let sid = state.auth.create_session(user).await;
    let secure = secure_cookies_enabled();
    let cookie = build_session_cookie(&sid, secure);
    let mut resp = Redirect::temporary("/").into_response();
    if let Ok(hv) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().append(header::SET_COOKIE, hv);
    }
    let clear_binding = build_clear_oidc_state_cookie(secure);
    if let Ok(hv) = HeaderValue::from_str(&clear_binding) {
        resp.headers_mut().append(header::SET_COOKIE, hv);
    }
    resp
}

// ---------------------------------------------------------------------------
// Helpers (Base64URL, CSPRNG, URL-encode, Env)
// ---------------------------------------------------------------------------

fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn parse_csv_env(key: &str) -> Vec<String> {
    env_nonempty(key)
        .map(|raw| {
            raw.split(',')
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn random_urlsafe_token(num_bytes: usize) -> String {
    let mut buf = vec![0u8; num_bytes];
    let rng = SystemRandom::new();
    if rng.fill(&mut buf).is_err() {
        // Fallback entropy source only if OS CSPRNG ever failed
        let u = uuid::Uuid::new_v4();
        return b64url_encode(u.as_bytes());
    }
    b64url_encode(&buf)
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

pub(crate) fn b64url_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3f) as usize] as char);
        }
    }
    out
}

pub(crate) fn b64url_decode(input: &str) -> Option<Vec<u8>> {
    let s = input.trim().trim_end_matches('=');
    let mut out = Vec::with_capacity((s.len() * 3) / 4);
    let mut buf = 0u32;
    let mut bits = 0u8;
    for b in s.bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};

    #[test]
    fn password_hash_and_verify_roundtrip() {
        let h = hash_password("s3cr3t-pass!").expect("hash");
        assert!(h.starts_with("$pbkdf2-sha256$i=600000$"));
        assert!(verify_password("s3cr3t-pass!", &h));
        assert!(!verify_password("wrong-pass", &h));
        assert!(!verify_password("s3cr3t-pass!", "malformed"));
    }

    #[test]
    fn pkce_s256_matches_rfc7636_test_vector() {
        // RFC 7636 Appendix B test vector
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            pkce_s256_challenge(verifier),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn oidc_es256_jwks_signature_and_claims_verify() {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
            .expect("gen es256");
        let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
            .expect("from_pkcs8");
        let pub_bytes = kp.public_key().as_ref();
        assert_eq!(pub_bytes.len(), 65);
        assert_eq!(pub_bytes[0], 0x04);
        let jwks = JwksDoc {
            keys: vec![JwkKey {
                kty: "EC".into(),
                kid: Some("k1".into()),
                alg: Some("ES256".into()),
                n: None,
                e: None,
                crv: Some("P-256".into()),
                x: Some(b64url_encode(&pub_bytes[1..33])),
                y: Some(b64url_encode(&pub_bytes[33..65])),
            }],
        };
        let header_b64 = b64url_encode(br#"{"alg":"ES256","kid":"k1","typ":"JWT"}"#);
        let payload = serde_json::json!({
            "iss": "https://idp.example.com",
            "sub": "u-123",
            "aud": "pc-client",
            "exp": 2_000_000_000u64,
            "nonce": "n-xyz",
            "email": "alice@example.com",
            "name": "Alice",
            "groups": ["engineering"]
        });
        let payload_b64 = b64url_encode(&serde_json::to_vec(&payload).expect("json"));
        let signing_input = format!("{header_b64}.{payload_b64}");
        let sig = kp.sign(&rng, signing_input.as_bytes()).expect("sign");
        let jwt = format!("{signing_input}.{}", b64url_encode(sig.as_ref()));

        let claims = verify_oidc_id_token(
            &jwt,
            &jwks,
            "https://idp.example.com",
            "pc-client",
            "n-xyz",
            1_900_000_000,
        )
        .expect("valid ES256 id token");
        assert_eq!(claims["email"], "alice@example.com");

        // Wrong nonce rejected
        assert!(
            verify_oidc_id_token(
                &jwt,
                &jwks,
                "https://idp.example.com",
                "pc-client",
                "wrong-nonce",
                1_900_000_000,
            )
            .is_err()
        );
        // Expired token rejected
        assert!(
            verify_oidc_id_token(
                &jwt,
                &jwks,
                "https://idp.example.com",
                "pc-client",
                "n-xyz",
                2_000_000_500,
            )
            .is_err()
        );

        // Allowlist check
        let cfg = OidcConfig {
            issuer: "https://idp.example.com".into(),
            client_id: "pc-client".into(),
            client_secret: None,
            redirect_uri: "http://localhost:8765/api/auth/oidc/callback".into(),
            provider_name: "Example".into(),
            scopes: "openid profile email".into(),
            allowed_emails: vec!["alice@example.com".into()],
            allowed_groups: vec!["engineering".into()],
        };
        let u = check_oidc_allowlists(&cfg, &claims).expect("allowlisted");
        assert_eq!(u.name, "Alice");
    }

    #[test]
    fn cidr_and_cookie_helpers_work() {
        let c4 = CidrRange::parse("192.0.2.0/24").expect("v4");
        assert!(c4.contains("192.0.2.6".parse().expect("ip")));
        assert!(!c4.contains("192.0.3.6".parse().expect("ip")));
        let c6 = CidrRange::parse("::1/128").expect("v6");
        assert!(c6.contains("::1".parse().expect("ip")));

        let mut hm = HeaderMap::new();
        hm.insert(
            header::COOKIE,
            HeaderValue::from_static("foo=1; pc_session=abc123; bar=2"),
        );
        assert_eq!(
            extract_cookie(&hm, SESSION_COOKIE_NAME).as_deref(),
            Some("abc123")
        );
    }

    #[test]
    fn constant_time_eq_has_no_length_early_return() {
        // Different lengths never compare equal, including the
        // all-zero-bytes corner where a truncated length fold would
        // wrongly claim equality.
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
        assert!(!constant_time_eq(b"abcd", b"abc"));
        assert!(!constant_time_eq(&[0u8; 256], &[]));
        assert!(!constant_time_eq(&[0u8; 512], &[0u8; 256]));
        assert!(constant_time_eq(&[], &[]));
    }

    #[test]
    fn oidc_nbf_in_future_is_rejected() {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
            .expect("gen es256");
        let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
            .expect("from_pkcs8");
        let pub_bytes = kp.public_key().as_ref();
        let jwks = JwksDoc {
            keys: vec![JwkKey {
                kty: "EC".into(),
                kid: Some("k1".into()),
                alg: Some("ES256".into()),
                n: None,
                e: None,
                crv: Some("P-256".into()),
                x: Some(b64url_encode(&pub_bytes[1..33])),
                y: Some(b64url_encode(&pub_bytes[33..65])),
            }],
        };
        let header_b64 = b64url_encode(br#"{"alg":"ES256","kid":"k1","typ":"JWT"}"#);
        let payload = serde_json::json!({
            "iss": "https://idp.example.com",
            "sub": "u-123",
            "aud": "pc-client",
            "exp": 2_000_000_000u64,
            "nbf": 1_900_000_000u64,
            "nonce": "n-xyz"
        });
        let payload_b64 = b64url_encode(&serde_json::to_vec(&payload).expect("json"));
        let signing_input = format!("{header_b64}.{payload_b64}");
        let sig = kp.sign(&rng, signing_input.as_bytes()).expect("sign");
        let jwt = format!("{signing_input}.{}", b64url_encode(sig.as_ref()));
        // now is 1000 s before nbf (beyond the 60 s leeway) -> rejected.
        let err = verify_oidc_id_token(
            &jwt,
            &jwks,
            "https://idp.example.com",
            "pc-client",
            "n-xyz",
            1_899_999_000,
        )
        .expect_err("nbf future token");
        assert!(err.contains("nbf"), "err: {err}");
        // After nbf the same token verifies.
        assert!(
            verify_oidc_id_token(
                &jwt,
                &jwks,
                "https://idp.example.com",
                "pc-client",
                "n-xyz",
                1_900_000_100,
            )
            .is_ok()
        );
    }
}
