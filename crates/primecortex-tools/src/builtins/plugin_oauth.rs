//! Native Pure-Rust OAuth 2.0 + PKCE (`S256`) + Auto-Refresh engine for Native Plugins.
//!
//! Covers 34+ SaaS & Enterprise connectors grouped into shared OAuth provider families
//! (e.g. one Google login connects Gmail, Google Drive, Google Calendar, Docs, Sheets & Cloud;
//! one Microsoft login connects Outlook, Teams, OneDrive, SharePoint & Azure DevOps;
//! one Atlassian login connects Jira & Confluence with automatic Cloud-ID resolution).
//!
//! Zero external sidecars — speaks standard RFC 6749 + RFC 7636 directly via `reqwest`,
//! persists OAuth app credentials and tokens with `0o600` permissions in `<data_dir>`,
//! and refreshes expired access tokens transparently in the background.

use super::native_plugins::{NativePluginEntry, NativePluginsConfig};
use primecortex_types::{PrimeCortexError, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Static OAuth 2.0 provider specification for a plugin family.
#[derive(Debug, Clone, Copy)]
pub struct OAuthFamilySpec {
    /// Family identifier (e.g. `"google"`, `"microsoft"`, `"atlassian"`, `"slack"`).
    pub family: &'static str,
    /// Human-friendly provider label (e.g. `"Google"`, `"Microsoft"`, `"Atlassian"`).
    pub display_name: &'static str,
    /// Login button caption (e.g. `"Mit Google anmelden"`).
    pub button_label: &'static str,
    /// OAuth 2.0 authorization endpoint.
    pub authorize_url: &'static str,
    /// OAuth 2.0 token endpoint.
    pub token_url: &'static str,
    /// Default scopes requested for the family bundle.
    pub default_scopes: &'static str,
    /// Extra query parameters appended to the authorize URL (e.g. `access_type=offline`).
    pub extra_auth_params: &'static [(&'static str, &'static str)],
    /// Whether the provider requires HTTP Basic auth (`client_id:client_secret`) on the token endpoint.
    pub token_basic_auth: bool,
    /// Whether PKCE (`S256`) should be sent.
    pub use_pkce: bool,
    /// Direct URL to the vendor's OAuth app console for quick one-time setup.
    pub console_url: &'static str,
    /// Environment variable prefix (e.g. `PRIMECORTEX_OAUTH_GOOGLE`).
    pub env_prefix: &'static str,
    /// Plugin IDs belonging to this OAuth family.
    pub plugin_ids: &'static [&'static str],
}

/// All built-in OAuth 2.0 provider families (25 families covering 34+ native plugins).
pub const OAUTH_FAMILIES: &[OAuthFamilySpec] = &[
    OAuthFamilySpec {
        family: "google",
        display_name: "Google Workspace",
        button_label: "Mit Google anmelden",
        authorize_url: "https://accounts.google.com/o/oauth2/v2/auth",
        token_url: "https://oauth2.googleapis.com/token",
        default_scopes: "openid email profile https://www.googleapis.com/auth/gmail.modify https://www.googleapis.com/auth/drive.readonly https://www.googleapis.com/auth/drive.file https://www.googleapis.com/auth/calendar https://www.googleapis.com/auth/documents https://www.googleapis.com/auth/spreadsheets",
        extra_auth_params: &[("access_type", "offline"), ("prompt", "consent")],
        token_basic_auth: false,
        use_pkce: true,
        console_url: "https://console.cloud.google.com/apis/credentials",
        env_prefix: "PRIMECORTEX_OAUTH_GOOGLE",
        plugin_ids: &[
            "google-gmail",
            "google-drive",
            "google-calendar",
            "google-docs",
            "google-sheets",
            "google-cloud",
        ],
    },
    OAuthFamilySpec {
        family: "microsoft",
        display_name: "Microsoft 365",
        button_label: "Mit Microsoft anmelden",
        authorize_url: "https://login.microsoftonline.com/common/oauth2/v2.0/authorize",
        token_url: "https://login.microsoftonline.com/common/oauth2/v2.0/token",
        default_scopes: "offline_access openid profile email User.Read Mail.ReadWrite Calendars.ReadWrite Files.ReadWrite Chat.ReadWrite Sites.Read.All",
        extra_auth_params: &[("response_mode", "query")],
        token_basic_auth: false,
        use_pkce: true,
        console_url: "https://portal.azure.com/#view/Microsoft_AAD_RegisteredApps/ApplicationsListBlade",
        env_prefix: "PRIMECORTEX_OAUTH_MICROSOFT",
        plugin_ids: &[
            "microsoft-outlook",
            "microsoft-teams",
            "microsoft-onedrive",
            "microsoft-sharepoint",
            "microsoft-azure-devops",
        ],
    },
    OAuthFamilySpec {
        family: "atlassian",
        display_name: "Atlassian (Jira & Confluence)",
        button_label: "Mit Atlassian anmelden",
        authorize_url: "https://auth.atlassian.com/authorize",
        token_url: "https://auth.atlassian.com/oauth/token",
        default_scopes: "offline_access read:me read:jira-work write:jira-work read:jira-user read:confluence-content.all write:confluence-content search:confluence",
        extra_auth_params: &[("audience", "api.atlassian.com"), ("prompt", "consent")],
        token_basic_auth: false,
        use_pkce: true,
        console_url: "https://developer.atlassian.com/console/myapps/",
        env_prefix: "PRIMECORTEX_OAUTH_ATLASSIAN",
        plugin_ids: &["atlassian-jira", "atlassian-confluence"],
    },
    OAuthFamilySpec {
        family: "bitbucket",
        display_name: "Bitbucket",
        button_label: "Mit Bitbucket anmelden",
        authorize_url: "https://bitbucket.org/site/oauth2/authorize",
        token_url: "https://bitbucket.org/site/oauth2/access_token",
        default_scopes: "account repository pullrequest:write issue:write",
        extra_auth_params: &[],
        token_basic_auth: true,
        use_pkce: false,
        console_url: "https://bitbucket.org/account/settings/app-passwords/",
        env_prefix: "PRIMECORTEX_OAUTH_BITBUCKET",
        plugin_ids: &["atlassian-bitbucket"],
    },
    OAuthFamilySpec {
        family: "github",
        display_name: "GitHub",
        button_label: "Mit GitHub anmelden",
        authorize_url: "https://github.com/login/oauth/authorize",
        token_url: "https://github.com/login/oauth/access_token",
        default_scopes: "repo read:user read:org",
        extra_auth_params: &[],
        token_basic_auth: false,
        use_pkce: true,
        console_url: "https://github.com/settings/developers",
        env_prefix: "PRIMECORTEX_OAUTH_GITHUB",
        plugin_ids: &["github"],
    },
    OAuthFamilySpec {
        family: "gitlab",
        display_name: "GitLab",
        button_label: "Mit GitLab anmelden",
        authorize_url: "https://gitlab.com/oauth/authorize",
        token_url: "https://gitlab.com/oauth/token",
        default_scopes: "api read_user",
        extra_auth_params: &[],
        token_basic_auth: false,
        use_pkce: true,
        console_url: "https://gitlab.com/-/user_settings/applications",
        env_prefix: "PRIMECORTEX_OAUTH_GITLAB",
        plugin_ids: &["gitlab"],
    },
    OAuthFamilySpec {
        family: "slack",
        display_name: "Slack",
        button_label: "Mit Slack anmelden",
        authorize_url: "https://slack.com/oauth/v2/authorize",
        token_url: "https://slack.com/api/oauth.v2.access",
        default_scopes: "channels:read channels:history chat:write users:read",
        extra_auth_params: &[],
        token_basic_auth: false,
        use_pkce: false,
        console_url: "https://api.slack.com/apps",
        env_prefix: "PRIMECORTEX_OAUTH_SLACK",
        plugin_ids: &["slack"],
    },
    OAuthFamilySpec {
        family: "notion",
        display_name: "Notion",
        button_label: "Mit Notion anmelden",
        authorize_url: "https://api.notion.com/v1/oauth/authorize",
        token_url: "https://api.notion.com/v1/oauth/token",
        default_scopes: "",
        extra_auth_params: &[("owner", "user")],
        token_basic_auth: true,
        use_pkce: false,
        console_url: "https://www.notion.so/profile/integrations",
        env_prefix: "PRIMECORTEX_OAUTH_NOTION",
        plugin_ids: &["notion"],
    },
    OAuthFamilySpec {
        family: "linear",
        display_name: "Linear",
        button_label: "Mit Linear anmelden",
        authorize_url: "https://linear.app/oauth/authorize",
        token_url: "https://api.linear.app/oauth/token",
        default_scopes: "read write issues:create",
        extra_auth_params: &[("prompt", "consent")],
        token_basic_auth: false,
        use_pkce: true,
        console_url: "https://linear.app/settings/api/applications",
        env_prefix: "PRIMECORTEX_OAUTH_LINEAR",
        plugin_ids: &["linear"],
    },
    OAuthFamilySpec {
        family: "figma",
        display_name: "Figma",
        button_label: "Mit Figma anmelden",
        authorize_url: "https://www.figma.com/oauth",
        token_url: "https://api.figma.com/v1/oauth/token",
        default_scopes: "files:read file_comments:write",
        extra_auth_params: &[],
        token_basic_auth: false,
        use_pkce: true,
        console_url: "https://www.figma.com/developers/apps",
        env_prefix: "PRIMECORTEX_OAUTH_FIGMA",
        plugin_ids: &["figma"],
    },
    OAuthFamilySpec {
        family: "dropbox",
        display_name: "Dropbox",
        button_label: "Mit Dropbox anmelden",
        authorize_url: "https://www.dropbox.com/oauth2/authorize",
        token_url: "https://api.dropboxapi.com/oauth2/token",
        default_scopes: "files.metadata.read files.content.read files.content.write",
        extra_auth_params: &[("token_access_type", "offline")],
        token_basic_auth: false,
        use_pkce: true,
        console_url: "https://www.dropbox.com/developers/apps",
        env_prefix: "PRIMECORTEX_OAUTH_DROPBOX",
        plugin_ids: &["dropbox"],
    },
    OAuthFamilySpec {
        family: "box",
        display_name: "Box",
        button_label: "Mit Box anmelden",
        authorize_url: "https://account.box.com/api/oauth2/authorize",
        token_url: "https://api.box.com/oauth2/token",
        default_scopes: "root_readwrite",
        extra_auth_params: &[],
        token_basic_auth: false,
        use_pkce: true,
        console_url: "https://app.box.com/developers/console",
        env_prefix: "PRIMECORTEX_OAUTH_BOX",
        plugin_ids: &["box"],
    },
    OAuthFamilySpec {
        family: "hubspot",
        display_name: "HubSpot",
        button_label: "Mit HubSpot anmelden",
        authorize_url: "https://app.hubspot.com/oauth/authorize",
        token_url: "https://api.hubapi.com/oauth/v1/token",
        default_scopes: "crm.objects.contacts.read crm.objects.deals.read crm.objects.companies.read",
        extra_auth_params: &[],
        token_basic_auth: false,
        use_pkce: false,
        console_url: "https://developers.hubspot.com/",
        env_prefix: "PRIMECORTEX_OAUTH_HUBSPOT",
        plugin_ids: &["hubspot"],
    },
    OAuthFamilySpec {
        family: "salesforce",
        display_name: "Salesforce",
        button_label: "Mit Salesforce anmelden",
        authorize_url: "https://login.salesforce.com/services/oauth2/authorize",
        token_url: "https://login.salesforce.com/services/oauth2/token",
        default_scopes: "api refresh_token offline_access",
        extra_auth_params: &[],
        token_basic_auth: false,
        use_pkce: true,
        console_url: "https://developer.salesforce.com/",
        env_prefix: "PRIMECORTEX_OAUTH_SALESFORCE",
        plugin_ids: &["salesforce"],
    },
    OAuthFamilySpec {
        family: "zoom",
        display_name: "Zoom",
        button_label: "Mit Zoom anmelden",
        authorize_url: "https://zoom.us/oauth/authorize",
        token_url: "https://zoom.us/oauth/token",
        default_scopes: "meeting:read meeting:write user:read",
        extra_auth_params: &[],
        token_basic_auth: true,
        use_pkce: true,
        console_url: "https://marketplace.zoom.us/develop/create",
        env_prefix: "PRIMECORTEX_OAUTH_ZOOM",
        plugin_ids: &["zoom"],
    },
    OAuthFamilySpec {
        family: "asana",
        display_name: "Asana",
        button_label: "Mit Asana anmelden",
        authorize_url: "https://app.asana.com/-/oauth_authorize",
        token_url: "https://app.asana.com/-/oauth_token",
        default_scopes: "default",
        extra_auth_params: &[],
        token_basic_auth: false,
        use_pkce: true,
        console_url: "https://app.asana.com/0/my-apps",
        env_prefix: "PRIMECORTEX_OAUTH_ASANA",
        plugin_ids: &["asana"],
    },
    OAuthFamilySpec {
        family: "monday",
        display_name: "Monday.com",
        button_label: "Mit Monday anmelden",
        authorize_url: "https://auth.monday.com/oauth2/authorize",
        token_url: "https://auth.monday.com/oauth2/token",
        default_scopes: "boards:read boards:write updates:write",
        extra_auth_params: &[],
        token_basic_auth: false,
        use_pkce: false,
        console_url: "https://monday.com/developers/apps",
        env_prefix: "PRIMECORTEX_OAUTH_MONDAY",
        plugin_ids: &["monday"],
    },
    OAuthFamilySpec {
        family: "clickup",
        display_name: "ClickUp",
        button_label: "Mit ClickUp anmelden",
        authorize_url: "https://app.clickup.com/api",
        token_url: "https://api.clickup.com/api/v2/oauth/token",
        default_scopes: "",
        extra_auth_params: &[],
        token_basic_auth: false,
        use_pkce: false,
        console_url: "https://app.clickup.com/settings/apps",
        env_prefix: "PRIMECORTEX_OAUTH_CLICKUP",
        plugin_ids: &["clickup"],
    },
    OAuthFamilySpec {
        family: "airtable",
        display_name: "Airtable",
        button_label: "Mit Airtable anmelden",
        authorize_url: "https://airtable.com/oauth2/v1/authorize",
        token_url: "https://airtable.com/oauth2/v1/token",
        default_scopes: "data.records:read data.records:write schema.bases:read",
        extra_auth_params: &[],
        token_basic_auth: true,
        use_pkce: true,
        console_url: "https://airtable.com/create/oauth",
        env_prefix: "PRIMECORTEX_OAUTH_AIRTABLE",
        plugin_ids: &["airtable"],
    },
    OAuthFamilySpec {
        family: "discord",
        display_name: "Discord",
        button_label: "Mit Discord anmelden",
        authorize_url: "https://discord.com/oauth2/authorize",
        token_url: "https://discord.com/api/oauth2/token",
        default_scopes: "identify guilds",
        extra_auth_params: &[],
        token_basic_auth: false,
        use_pkce: true,
        console_url: "https://discord.com/developers/applications",
        env_prefix: "PRIMECORTEX_OAUTH_DISCORD",
        plugin_ids: &["discord"],
    },
    OAuthFamilySpec {
        family: "intercom",
        display_name: "Intercom",
        button_label: "Mit Intercom anmelden",
        authorize_url: "https://app.intercom.com/oauth",
        token_url: "https://api.intercom.io/auth/eagle/token",
        default_scopes: "",
        extra_auth_params: &[],
        token_basic_auth: false,
        use_pkce: false,
        console_url: "https://app.intercom.com/a/apps/_/developer-hub",
        env_prefix: "PRIMECORTEX_OAUTH_INTERCOM",
        plugin_ids: &["intercom"],
    },
    OAuthFamilySpec {
        family: "pagerduty",
        display_name: "PagerDuty",
        button_label: "Mit PagerDuty anmelden",
        authorize_url: "https://identity.pagerduty.com/oauth/authorize",
        token_url: "https://identity.pagerduty.com/oauth/token",
        default_scopes: "read write",
        extra_auth_params: &[],
        token_basic_auth: false,
        use_pkce: true,
        console_url: "https://developer.pagerduty.com/",
        env_prefix: "PRIMECORTEX_OAUTH_PAGERDUTY",
        plugin_ids: &["pagerduty"],
    },
    OAuthFamilySpec {
        family: "stripe",
        display_name: "Stripe",
        button_label: "Mit Stripe anmelden",
        authorize_url: "https://connect.stripe.com/oauth/authorize",
        token_url: "https://connect.stripe.com/oauth/token",
        default_scopes: "read_write",
        extra_auth_params: &[],
        token_basic_auth: false,
        use_pkce: false,
        console_url: "https://dashboard.stripe.com/settings/applications",
        env_prefix: "PRIMECORTEX_OAUTH_STRIPE",
        plugin_ids: &["stripe"],
    },
    OAuthFamilySpec {
        family: "vercel",
        display_name: "Vercel",
        button_label: "Mit Vercel anmelden",
        authorize_url: "https://vercel.com/oauth/authorize",
        token_url: "https://api.vercel.com/v2/oauth/access_token",
        default_scopes: "",
        extra_auth_params: &[],
        token_basic_auth: false,
        use_pkce: true,
        console_url: "https://vercel.com/dashboard/integrations/console",
        env_prefix: "PRIMECORTEX_OAUTH_VERCEL",
        plugin_ids: &["vercel"],
    },
    OAuthFamilySpec {
        family: "netlify",
        display_name: "Netlify",
        button_label: "Mit Netlify anmelden",
        authorize_url: "https://app.netlify.com/authorize",
        token_url: "https://api.netlify.com/oauth/token",
        default_scopes: "",
        extra_auth_params: &[],
        token_basic_auth: false,
        use_pkce: false,
        console_url: "https://app.netlify.com/user/applications",
        env_prefix: "PRIMECORTEX_OAUTH_NETLIFY",
        plugin_ids: &["netlify"],
    },
    OAuthFamilySpec {
        family: "sentry",
        display_name: "Sentry",
        button_label: "Mit Sentry anmelden",
        authorize_url: "https://sentry.io/oauth/authorize/",
        token_url: "https://sentry.io/oauth/token/",
        default_scopes: "project:read event:read org:read",
        extra_auth_params: &[],
        token_basic_auth: false,
        use_pkce: false,
        console_url: "https://sentry.io/settings/account/api/applications/",
        env_prefix: "PRIMECORTEX_OAUTH_SENTRY",
        plugin_ids: &["sentry"],
    },
];

/// Look up the OAuth provider family for either a plugin id (e.g. `"google-drive"`)
/// or a family id (e.g. `"google"`).
#[must_use]
pub fn oauth_family_for(id_or_family: &str) -> Option<&'static OAuthFamilySpec> {
    OAUTH_FAMILIES
        .iter()
        .find(|f| f.family == id_or_family || f.plugin_ids.contains(&id_or_family))
}

/// Last-two-labels registrable domain of a host (naive public-suffix
/// handling: good enough to separate provider brands, e.g.
/// `oauth2.googleapis.com` -> `googleapis.com`).
fn registrable_domain(host: &str) -> String {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() >= 2 {
        format!("{}.{}", labels[labels.len() - 2], labels[labels.len() - 1])
    } else {
        host
    }
}

/// Registrable domains a family's custom endpoints may live on, derived
/// from the built-in authorize/token URLs of the family spec.
fn family_allowed_domains(spec: &OAuthFamilySpec) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for url in [spec.authorize_url, spec.token_url] {
        if let Ok(parsed) = reqwest::Url::parse(url)
            && let Some(host) = parsed.host_str()
            && !host.is_empty()
        {
            out.insert(registrable_domain(host));
        }
    }
    out
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

/// Validate a custom/discovered OAuth endpoint before any secret or code
/// is sent to it (EXT-15): `https` only (exact loopback `http` excepted),
/// no userinfo, and the host must belong to the family's provider
/// domains. Applied at DCR adoption and at every use site.
fn validate_oauth_endpoint(spec: &OAuthFamilySpec, url: &str, what: &str) -> Result<()> {
    let parsed = reqwest::Url::parse(url.trim()).map_err(|e| {
        PrimeCortexError::InvalidInput(format!(
            "invalid OAuth {what} endpoint {url:?} for {}: {e}",
            spec.family
        ))
    })?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(PrimeCortexError::InvalidInput(format!(
            "OAuth {what} endpoint for {} must not contain userinfo",
            spec.family
        )));
    }
    let host = parsed.host_str().unwrap_or_default();
    if host.is_empty() {
        return Err(PrimeCortexError::InvalidInput(format!(
            "OAuth {what} endpoint for {} has no host",
            spec.family
        )));
    }
    if is_loopback_host(host) {
        if matches!(parsed.scheme(), "http" | "https") {
            return Ok(());
        }
        return Err(PrimeCortexError::InvalidInput(format!(
            "OAuth {what} endpoint for {} must use https (loopback http excepted)",
            spec.family
        )));
    }
    if parsed.scheme() != "https" {
        return Err(PrimeCortexError::InvalidInput(format!(
            "OAuth {what} endpoint for {} must use https (got scheme {:?} host {host:?})",
            spec.family,
            parsed.scheme()
        )));
    }
    if !family_allowed_domains(spec).contains(&registrable_domain(host)) {
        return Err(PrimeCortexError::InvalidInput(format!(
            "OAuth {what} endpoint host {host:?} is not a {} provider host",
            spec.family
        )));
    }
    Ok(())
}

/// Least-privilege scope set for connecting only `targets` of a
/// multi-plugin family (EXT-35): family baseline (auth/refresh) plus
/// each target plugin's own scopes. `None` when the family has a
/// single plugin or a target has no dedicated mapping — callers fall
/// back to the family `default_scopes` in those cases.
fn scopes_for_targets(spec: &OAuthFamilySpec, targets: &[String]) -> Option<String> {
    if spec.plugin_ids.len() <= 1 {
        return None;
    }
    let mut scopes: Vec<&'static str> = match spec.family {
        "google" => vec!["openid", "email", "profile"],
        "microsoft" => vec!["offline_access", "openid", "profile", "email"],
        "atlassian" => vec!["offline_access", "read:me"],
        _ => return None,
    };
    for target in targets {
        match (spec.family, target.as_str()) {
            ("google", "google-gmail") => {
                scopes.push("https://www.googleapis.com/auth/gmail.modify")
            }
            ("google", "google-drive") => {
                scopes.push("https://www.googleapis.com/auth/drive.readonly");
                scopes.push("https://www.googleapis.com/auth/drive.file");
            }
            ("google", "google-calendar") => {
                scopes.push("https://www.googleapis.com/auth/calendar")
            }
            ("google", "google-docs") => scopes.push("https://www.googleapis.com/auth/documents"),
            ("google", "google-sheets") => {
                scopes.push("https://www.googleapis.com/auth/spreadsheets")
            }
            ("google", "google-cloud") => {
                scopes.push("https://www.googleapis.com/auth/cloud-platform.read-only")
            }
            ("microsoft", "microsoft-outlook") => {
                scopes.push("User.Read");
                scopes.push("Mail.ReadWrite");
                scopes.push("Calendars.ReadWrite");
            }
            ("microsoft", "microsoft-teams") => scopes.push("Chat.ReadWrite"),
            ("microsoft", "microsoft-onedrive") => scopes.push("Files.ReadWrite"),
            ("microsoft", "microsoft-sharepoint") => scopes.push("Sites.Read.All"),
            ("microsoft", "microsoft-azure-devops") => {}
            ("atlassian", "atlassian-jira") => {
                scopes.push("read:jira-work");
                scopes.push("write:jira-work");
                scopes.push("read:jira-user");
            }
            ("atlassian", "atlassian-confluence") => {
                scopes.push("read:confluence-content.all");
                scopes.push("write:confluence-content");
                scopes.push("search:confluence");
            }
            _ => return None,
        }
    }
    Some(scopes.join(" "))
}

/// Char-boundary-safe client-id hint for family views (EXT-26):
/// first 12 *chars* plus an ellipsis when longer than 14 chars.
fn client_id_hint(client_id: &str) -> String {
    if client_id.chars().count() > 14 {
        format!("{}…", client_id.chars().take(12).collect::<String>())
    } else {
        client_id.to_owned()
    }
}

/// Provider-error summary for user-visible errors (EXT-16): only the
/// `error`/`error_description`-style fields, capped — raw token-endpoint
/// bodies (which may carry refresh/id tokens) are never echoed.
fn oauth_error_summary(v: &serde_json::Value) -> String {
    for key in ["error", "error_description", "error_message", "message"] {
        if let Some(s) = v.get(key).and_then(|x| x.as_str()) {
            return s.chars().take(200).collect();
        }
    }
    "no error details returned by the provider".to_owned()
}

/// Constant-time byte equality for binding-hash comparison (EXT-14).
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Hex-encoded SHA-256 of `s` (browser-binding hashes, EXT-14).
fn hex_sha256(s: &str) -> String {
    let digest = Sha256::digest(s.as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Persisted OAuth App credentials (per provider family) stored with `0o600` in `<data_dir>/oauth-apps.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OAuthAppCreds {
    pub client_id: String,
    #[serde(default)]
    pub client_secret: String,
    #[serde(default)]
    pub scopes: Option<String>,
    #[serde(default)]
    pub custom_authorize_url: Option<String>,
    #[serde(default)]
    pub custom_token_url: Option<String>,
}

/// File store `<data_dir>/oauth-apps.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OAuthAppsConfig {
    #[serde(default)]
    pub apps: BTreeMap<String, OAuthAppCreds>,
}

impl OAuthAppsConfig {
    #[must_use]
    pub fn path(data_dir: &Path) -> PathBuf {
        data_dir.join("oauth-apps.json")
    }

    #[must_use]
    pub fn load(data_dir: &Path) -> Self {
        let p = Self::path(data_dir);
        std::fs::read_to_string(&p)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, data_dir: &Path) -> Result<()> {
        std::fs::create_dir_all(data_dir)
            .map_err(|e| PrimeCortexError::Tool(format!("create data_dir: {e}")))?;
        let p = Self::path(data_dir);
        let body = serde_json::to_string_pretty(self)
            .map_err(|e| PrimeCortexError::Tool(format!("serialize oauth-apps: {e}")))?;
        write_private_atomic(&p, body.as_bytes())
    }

    /// Resolve effective OAuth App credentials for a family (env vars override saved config).
    #[must_use]
    pub fn resolve(&self, spec: &OAuthFamilySpec) -> Option<OAuthAppCreds> {
        let env_id = std::env::var(format!("{}_CLIENT_ID", spec.env_prefix))
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let env_secret = std::env::var(format!("{}_CLIENT_SECRET", spec.env_prefix))
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());

        let saved = self.apps.get(spec.family);
        let client_id = env_id
            .or_else(|| saved.map(|s| s.client_id.trim().to_owned()))
            .filter(|s| !s.is_empty())?;
        let client_secret = env_secret
            .or_else(|| saved.map(|s| s.client_secret.trim().to_owned()))
            .unwrap_or_default();
        Some(OAuthAppCreds {
            client_id,
            client_secret,
            scopes: saved.and_then(|s| s.scopes.clone()),
            custom_authorize_url: saved.and_then(|s| s.custom_authorize_url.clone()),
            custom_token_url: saved.and_then(|s| s.custom_token_url.clone()),
        })
    }
}

/// Official Remote-MCP / OAuth 2.1 resource URLs supporting RFC 9728 + RFC 8414 + RFC 7591
/// Dynamic Client Registration (DCR) — zero manual Client ID / Secret needed!
#[must_use]
pub fn dcr_resource_url_for(family: &str) -> Option<&'static str> {
    match family {
        "notion" => Some("https://mcp.notion.com"),
        "linear" => Some("https://mcp.linear.app"),
        "atlassian" => Some("https://mcp.atlassian.com"),
        "sentry" => Some("https://mcp.sentry.dev"),
        "figma" => Some("https://mcp.figma.com"),
        "asana" => Some("https://mcp.asana.com"),
        "intercom" => Some("https://mcp.intercom.com"),
        "vercel" => Some("https://mcp.vercel.com"),
        "stripe" => Some("https://mcp.stripe.com"),
        _ => None,
    }
}

/// Automatically discover OAuth 2.1 endpoints (RFC 9728 Protected Resource Metadata +
/// RFC 8414 Authorization Server Metadata) and register PrimeCortex via RFC 7591
/// Dynamic Client Registration (`POST /register`), saving the resulting `client_id`
/// atomically (`0o600`) in `<data_dir>/oauth-apps.json`.
pub async fn try_dynamic_client_registration(
    data_dir: &Path,
    spec: &OAuthFamilySpec,
    redirect_uri: &str,
) -> Result<OAuthAppCreds> {
    let resource_base = dcr_resource_url_for(spec.family).ok_or_else(|| {
        PrimeCortexError::InvalidInput(format!(
            "{} does not advertise OAuth 2.1 Dynamic Client Registration",
            spec.display_name
        ))
    })?;
    register_dcr_against(data_dir, spec.family, resource_base, redirect_uri).await
}

async fn register_dcr_against(
    data_dir: &Path,
    family: &str,
    resource_base: &str,
    redirect_uri: &str,
) -> Result<OAuthAppCreds> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(12))
        .user_agent("PrimeCortex/1.0")
        .build()
        .map_err(|e| PrimeCortexError::Tool(format!("dcr http client: {e}")))?;

    let base = resource_base.trim_end_matches('/');
    // Step 1: RFC 9728 Protected Resource Metadata (optional; falls back to resource_base)
    let mut auth_server = base.to_owned();
    let prm_url = format!("{base}/.well-known/oauth-protected-resource");
    if let Ok(resp) = client.get(&prm_url).send().await
        && resp.status().is_success()
        && let Ok(v) = resp.json::<serde_json::Value>().await
        && let Some(first) = v
            .get("authorization_servers")
            .and_then(|a| a.as_array())
            .and_then(|a| a.first())
            .and_then(|x| x.as_str())
    {
        auth_server = first.trim_end_matches('/').to_owned();
    }

    // Step 2: RFC 8414 Authorization Server Metadata
    let as_meta_url = if let Some((origin, path)) = split_origin_and_path(&auth_server) {
        if path.is_empty() {
            format!("{origin}/.well-known/oauth-authorization-server")
        } else {
            format!("{origin}/.well-known/oauth-authorization-server{path}")
        }
    } else {
        format!("{auth_server}/.well-known/oauth-authorization-server")
    };
    let meta_resp =
        client.get(&as_meta_url).send().await.map_err(|e| {
            PrimeCortexError::Tool(format!("OAuth metadata fetch {as_meta_url}: {e}"))
        })?;
    if !meta_resp.status().is_success() {
        return Err(PrimeCortexError::Tool(format!(
            "OAuth metadata HTTP {} at {as_meta_url}",
            meta_resp.status()
        )));
    }
    let meta: serde_json::Value = meta_resp
        .json()
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("parse OAuth metadata: {e}")))?;

    let authorize_ep = meta
        .get("authorization_endpoint")
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned);
    let token_ep = meta
        .get("token_endpoint")
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned);
    let reg_ep = meta
        .get("registration_endpoint")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            PrimeCortexError::Tool(format!(
                "OAuth server {auth_server} does not expose a dynamic registration_endpoint"
            ))
        })?;

    // EXT-15: discovered endpoints are adopted only when they belong to
    // the expected provider (https, or loopback for local fixtures).
    if let Some(spec) = oauth_family_for(family) {
        validate_oauth_endpoint(spec, &auth_server, "authorization server")?;
        if let Some(ep) = &authorize_ep {
            validate_oauth_endpoint(spec, ep, "authorize")?;
        }
        if let Some(ep) = &token_ep {
            validate_oauth_endpoint(spec, ep, "token")?;
        }
        validate_oauth_endpoint(spec, reg_ep, "registration")?;
    }

    // Step 3: RFC 7591 Dynamic Client Registration (public PKCE client)
    let reg_body = serde_json::json!({
        "client_name": "PrimeCortex",
        "redirect_uris": [redirect_uri],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
    });
    let reg_resp = client
        .post(reg_ep)
        .header("Accept", "application/json")
        .json(&reg_body)
        .send()
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("OAuth DCR POST {reg_ep}: {e}")))?;
    let status = reg_resp.status();
    let reg_json: serde_json::Value = reg_resp
        .json()
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("parse OAuth DCR response: {e}")))?;
    if !status.is_success() {
        let desc = reg_json
            .get("error_description")
            .or_else(|| reg_json.get("error"))
            .and_then(|v| v.as_str())
            .unwrap_or("registration rejected");
        return Err(PrimeCortexError::Tool(format!(
            "OAuth dynamic registration HTTP {status}: {desc}"
        )));
    }
    let client_id = reg_json
        .get("client_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| PrimeCortexError::Tool("OAuth DCR response missing client_id".into()))?
        .to_owned();
    let client_secret = reg_json
        .get("client_secret")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();

    let creds = OAuthAppCreds {
        client_id,
        client_secret,
        scopes: None,
        custom_authorize_url: authorize_ep,
        custom_token_url: token_ep,
    };
    let mut cfg = OAuthAppsConfig::load(data_dir);
    cfg.apps.insert(family.to_owned(), creds.clone());
    cfg.save(data_dir)?;
    Ok(creds)
}

fn split_origin_and_path(url: &str) -> Option<(&str, &str)> {
    let scheme_end = url.find("://")?;
    // SAFETY-UTF8: `scheme_end + 3` crosses the ASCII `://` found by `find`.
    #[allow(clippy::string_slice)]
    let rest = &url[scheme_end + 3..];
    match rest.find('/') {
        Some(slash) => {
            // SAFETY-UTF8: `scheme_end + 3 + slash` crosses the ASCII `://`
            // and lands on the `/` found by `find` in `rest`.
            #[allow(clippy::string_slice)]
            let origin = &url[..scheme_end + 3 + slash];
            // SAFETY-UTF8: `slash` is a boundary in `rest` per `find`.
            #[allow(clippy::string_slice)]
            let path = &rest[slash..];
            Some((origin, path))
        }
        None => Some((url, "")),
    }
}

/// Public view of one OAuth family (never exposes `client_secret`).
#[derive(Debug, Clone, Serialize)]
pub struct OAuthFamilyView {
    pub family: String,
    pub display_name: String,
    pub button_label: String,
    pub console_url: String,
    pub env_prefix: String,
    pub app_configured: bool,
    pub dcr_zero_config: bool,
    pub client_id_hint: Option<String>,
    pub connected_plugins: Vec<String>,
    pub plugin_ids: Vec<String>,
    pub default_scopes: String,
}

/// Build UI overview of all OAuth provider families.
#[must_use]
pub fn list_oauth_family_views(data_dir: &Path) -> Vec<OAuthFamilyView> {
    let apps = OAuthAppsConfig::load(data_dir);
    let plugins = NativePluginsConfig::load(data_dir);
    OAUTH_FAMILIES
        .iter()
        .map(|spec| {
            let resolved = apps.resolve(spec);
            let client_id_hint = resolved.as_ref().map(|c| client_id_hint(&c.client_id));
            let connected_plugins: Vec<String> = spec
                .plugin_ids
                .iter()
                .filter(|pid| {
                    plugins
                        .get_setting(pid, "token")
                        .is_some_and(|t| !t.trim().is_empty())
                })
                .map(|s| (*s).to_owned())
                .collect();
            OAuthFamilyView {
                family: spec.family.to_owned(),
                display_name: spec.display_name.to_owned(),
                button_label: spec.button_label.to_owned(),
                console_url: spec.console_url.to_owned(),
                env_prefix: spec.env_prefix.to_owned(),
                app_configured: resolved.is_some(),
                dcr_zero_config: dcr_resource_url_for(spec.family).is_some(),
                client_id_hint,
                connected_plugins,
                plugin_ids: spec.plugin_ids.iter().map(|s| (*s).to_owned()).collect(),
                default_scopes: spec.default_scopes.to_owned(),
            }
        })
        .collect()
}

/// Pending in-flight OAuth 2.0 authorization state (kept in memory with 15-minute TTL).
#[derive(Debug, Clone)]
pub struct PendingOAuthFlow {
    pub state: String,
    pub family: String,
    pub target_plugins: Vec<String>,
    pub redirect_uri: String,
    pub code_verifier: String,
    pub created_at_unix: i64,
    /// Hex SHA-256 of the per-flow browser binding token (EXT-14); only
    /// the browser that started the flow presents the matching token.
    pub browser_binding_hash: String,
}

/// Maximum simultaneously pending OAuth flows (EXT-36).
pub const MAX_PENDING_OAUTH_FLOWS: usize = 32;

/// Thread-safe store of active OAuth PKCE flows.
#[derive(Default)]
pub struct OAuthFlowStore {
    flows: Mutex<BTreeMap<String, PendingOAuthFlow>>,
}

/// Result returned when starting an OAuth 2.0 flow.
#[derive(Debug, Clone, Serialize)]
pub struct OAuthStartResult {
    pub family: String,
    pub display_name: String,
    pub auth_url: String,
    pub state: String,
    pub redirect_uri: String,
    pub target_plugins: Vec<String>,
    /// Secret per-flow browser binding token (EXT-14). The web layer must
    /// hand it to the starting browser only (httpOnly cookie) and present
    /// it back to `complete_callback`; it must not be exposed to scripts.
    pub browser_binding: String,
}

/// Result returned after completing an OAuth 2.0 callback exchange.
#[derive(Debug, Clone, Serialize)]
pub struct OAuthCompleteResult {
    pub family: String,
    pub display_name: String,
    pub connected_plugins: Vec<String>,
    pub has_refresh_token: bool,
    pub expires_at_unix: Option<i64>,
    pub account_hint: Option<String>,
}

impl OAuthFlowStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Start an OAuth 2.0 + PKCE (`S256`) flow for a plugin or provider family.
    ///
    /// When `connect_family` is `true`, a single sign-in connects every plugin in the
    /// family (e.g. Gmail + Drive + Calendar + Docs + Sheets at once).
    pub fn start_flow(
        &self,
        data_dir: &Path,
        plugin_or_family: &str,
        redirect_uri: &str,
        connect_family: bool,
    ) -> Result<OAuthStartResult> {
        let spec = oauth_family_for(plugin_or_family).ok_or_else(|| {
            PrimeCortexError::InvalidInput(format!(
                "plugin '{plugin_or_family}' does not have an OAuth 2.0 provider configured"
            ))
        })?;
        let apps = OAuthAppsConfig::load(data_dir);
        let creds = apps.resolve(spec).ok_or_else(|| {
            PrimeCortexError::InvalidInput(format!("OAUTH_APP_NOT_CONFIGURED:{}", spec.family))
        })?;

        let target_plugins: Vec<String> = if connect_family || spec.family == plugin_or_family {
            spec.plugin_ids.iter().map(|s| (*s).to_owned()).collect()
        } else {
            vec![plugin_or_family.to_owned()]
        };

        let state = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let code_verifier = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let code_challenge = pkce_s256_challenge(&code_verifier);

        let authorize_base = creds
            .custom_authorize_url
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(spec.authorize_url);
        // EXT-15: never send the user to a non-provider authorize endpoint.
        validate_oauth_endpoint(spec, authorize_base, "authorize")?;
        // EXT-35: an explicitly configured scope string wins; a
        // single-plugin connect requests only that plugin's scopes
        // (family baseline + its own); a family connect keeps defaults.
        let custom_scopes = creds
            .scopes
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(ToOwned::to_owned);
        let scopes: String = if let Some(s) = custom_scopes {
            s
        } else if connect_family || spec.family == plugin_or_family {
            spec.default_scopes.to_owned()
        } else {
            scopes_for_targets(spec, &target_plugins)
                .unwrap_or_else(|| spec.default_scopes.to_owned())
        };

        let mut params: Vec<(String, String)> = vec![
            ("response_type".into(), "code".into()),
            ("client_id".into(), creds.client_id),
            ("redirect_uri".into(), redirect_uri.to_owned()),
            ("state".into(), state.clone()),
        ];
        if !scopes.is_empty() {
            params.push(("scope".into(), scopes));
        }
        if spec.use_pkce {
            params.push(("code_challenge".into(), code_challenge));
            params.push(("code_challenge_method".into(), "S256".into()));
        }
        for (k, v) in spec.extra_auth_params {
            params.push(((*k).to_owned(), (*v).to_owned()));
        }

        let query = encode_query_params(&params);
        let sep = if authorize_base.contains('?') {
            "&"
        } else {
            "?"
        };
        let auth_url = format!("{authorize_base}{sep}{query}");

        let now = unix_now();
        // EXT-14: per-flow browser binding. Only its SHA-256 hash is
        // stored; the token itself goes back to the starting browser.
        let browser_binding = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let browser_binding_hash = hex_sha256(&browser_binding);
        // EXT-36: a poisoned lock is recovered (maps stay consistent), and
        // pending flows are capped instead of growing without bound.
        let mut guard = self.flows.lock().unwrap_or_else(|e| e.into_inner());
        // Prune expired flows (> 15 min)
        guard.retain(|_, f| now - f.created_at_unix < 900);
        if guard.len() >= MAX_PENDING_OAUTH_FLOWS {
            return Err(PrimeCortexError::InvalidInput(format!(
                "too many pending OAuth flows ({MAX_PENDING_OAUTH_FLOWS} maximum); \
                 complete or abandon an existing sign-in first"
            )));
        }
        guard.insert(
            state.clone(),
            PendingOAuthFlow {
                state: state.clone(),
                family: spec.family.to_owned(),
                target_plugins: target_plugins.clone(),
                redirect_uri: redirect_uri.to_owned(),
                code_verifier,
                created_at_unix: now,
                browser_binding_hash,
            },
        );
        drop(guard);

        Ok(OAuthStartResult {
            family: spec.family.to_owned(),
            display_name: spec.display_name.to_owned(),
            auth_url,
            state,
            redirect_uri: redirect_uri.to_owned(),
            target_plugins,
            browser_binding,
        })
    }

    /// Complete the OAuth 2.0 callback: validate `state`, exchange `code` for tokens,
    /// resolve tenant base URLs (Atlassian Cloud ID / Salesforce instance_url) when applicable,
    /// and persist tokens into `native-plugins.json`.
    pub async fn complete_callback(
        &self,
        data_dir: &Path,
        state: &str,
        code: &str,
        browser_binding: &str,
    ) -> Result<OAuthCompleteResult> {
        // EXT-14: only the browser that started the flow (presenting the
        // binding token issued at start) may complete it. A mismatch
        // leaves the flow in place for the legitimate browser.
        let pending = {
            let mut guard = self
                .flows
                .lock()
                .map_err(|_| PrimeCortexError::Tool("oauth flow lock poisoned".into()))?;
            let Some(existing) = guard.get(state) else {
                return Err(PrimeCortexError::InvalidInput(
                    "invalid or expired OAuth state parameter".into(),
                ));
            };
            if !ct_eq(
                hex_sha256(browser_binding).as_bytes(),
                existing.browser_binding_hash.as_bytes(),
            ) {
                return Err(PrimeCortexError::InvalidInput(
                    "OAuth callback browser binding mismatch; \
                     complete the sign-in in the browser that started it"
                        .into(),
                ));
            }
            guard.remove(state).ok_or_else(|| {
                PrimeCortexError::InvalidInput("invalid or expired OAuth state parameter".into())
            })?
        };

        if unix_now() - pending.created_at_unix > 900 {
            return Err(PrimeCortexError::InvalidInput(
                "OAuth login expired (took longer than 15 minutes) — please try again".into(),
            ));
        }

        let spec = oauth_family_for(&pending.family)
            .ok_or_else(|| PrimeCortexError::Tool("unknown OAuth family".into()))?;
        let apps = OAuthAppsConfig::load(data_dir);
        let creds = apps.resolve(spec).ok_or_else(|| {
            PrimeCortexError::InvalidInput("OAuth app credentials missing for family".into())
        })?;

        let token_url = creds
            .custom_token_url
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(spec.token_url);
        // EXT-15: never send the code/client secret off-provider.
        validate_oauth_endpoint(spec, token_url, "token")?;

        let token_json = exchange_token(
            token_url,
            spec,
            &creds,
            &[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", pending.redirect_uri.as_str()),
            ],
            spec.use_pkce.then_some(pending.code_verifier.as_str()),
        )
        .await?;

        let access_token = extract_access_token(&token_json).ok_or_else(|| {
            PrimeCortexError::Tool(format!(
                "OAuth provider did not return an access_token: {}",
                oauth_error_summary(&token_json)
            ))
        })?;
        let refresh_token = token_json
            .get("refresh_token")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        let expires_at_unix = token_json
            .get("expires_in")
            .and_then(|v| v.as_i64())
            .map(|secs| unix_now() + secs);
        let salesforce_instance = token_json
            .get("instance_url")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        let account_hint = token_json
            .get("authed_user")
            .and_then(|u| u.get("id"))
            .and_then(|v| v.as_str())
            .or_else(|| token_json.get("workspace_name").and_then(|v| v.as_str()))
            .or_else(|| {
                token_json
                    .get("team")
                    .and_then(|t| t.get("name"))
                    .and_then(|v| v.as_str())
            })
            .map(ToOwned::to_owned);

        // Atlassian Cloud: automatically resolve the user's cloud_id for Jira & Confluence!
        let atlassian_cloud_id = if spec.family == "atlassian" {
            fetch_atlassian_cloud_id(&access_token).await
        } else {
            None
        };

        let mut cfg = NativePluginsConfig::load(data_dir);
        for pid in &pending.target_plugins {
            let entry: &mut NativePluginEntry = cfg.plugins.entry(pid.clone()).or_default();
            entry.enabled = true;
            entry.settings.insert("token".into(), access_token.clone());
            entry.settings.insert("auth_method".into(), "oauth2".into());
            entry
                .settings
                .insert("oauth_family".into(), spec.family.to_owned());
            if let Some(ref rt) = refresh_token {
                entry
                    .settings
                    .insert("oauth_refresh_token".into(), rt.clone());
            }
            if let Some(exp) = expires_at_unix {
                entry
                    .settings
                    .insert("oauth_expires_at".into(), exp.to_string());
            }
            if let Some(ref inst) = salesforce_instance {
                entry.settings.insert("base_url".into(), inst.clone());
            }
            if let Some(ref cid) = atlassian_cloud_id {
                if pid == "atlassian-jira" {
                    entry.settings.insert(
                        "base_url".into(),
                        format!("https://api.atlassian.com/ex/jira/{cid}"),
                    );
                } else if pid == "atlassian-confluence" {
                    entry.settings.insert(
                        "base_url".into(),
                        format!("https://api.atlassian.com/ex/confluence/{cid}"),
                    );
                }
            }
        }
        cfg.save(data_dir)?;

        Ok(OAuthCompleteResult {
            family: spec.family.to_owned(),
            display_name: spec.display_name.to_owned(),
            connected_plugins: pending.target_plugins,
            has_refresh_token: refresh_token.is_some(),
            expires_at_unix,
            account_hint,
        })
    }
}

/// Per-family async locks serializing token refresh (EXT-13): with
/// rotating refresh tokens, parallel refreshers must not exchange the
/// same token twice or overwrite each other's rotated credentials.
static REFRESH_LOCKS: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    OnceLock::new();

fn refresh_lock_for(family: &str) -> Arc<tokio::sync::Mutex<()>> {
    let locks = REFRESH_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = locks.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(family.to_owned())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

/// Ensure a plugin's OAuth access token is still fresh; if within 60 s of expiry and a
/// `oauth_refresh_token` is present, transparently refresh and persist the new token.
pub async fn ensure_fresh_oauth_token(data_dir: &Path, plugin_id: &str) -> Option<String> {
    let spec = oauth_family_for(plugin_id)?;
    // Single-flight per family (EXT-13): serialize refreshers, then
    // re-read the persisted state under the lock.
    let refresh_lock = refresh_lock_for(spec.family);
    let _refresh_guard = refresh_lock.lock().await;
    let cfg = NativePluginsConfig::load(data_dir);
    let current = cfg.get_setting(plugin_id, "token")?;
    let auth_method = cfg.get_setting(plugin_id, "auth_method");
    if auth_method.as_deref() != Some("oauth2") {
        return Some(current);
    }
    let exp = cfg
        .get_setting(plugin_id, "oauth_expires_at")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(i64::MAX);
    if unix_now() + 60 < exp {
        return Some(current);
    }
    let refresh = cfg.get_setting(plugin_id, "oauth_refresh_token")?;
    let apps = OAuthAppsConfig::load(data_dir);
    let creds = apps.resolve(spec)?;
    let token_url = creds
        .custom_token_url
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(spec.token_url);
    // EXT-15: never send the refresh token off-provider.
    validate_oauth_endpoint(spec, token_url, "token").ok()?;

    let refreshed = exchange_token(
        token_url,
        spec,
        &creds,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh.as_str()),
        ],
        None,
    )
    .await
    .ok()?;
    let new_access = extract_access_token(&refreshed)?;
    let new_refresh = refreshed
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned);
    let new_exp = refreshed
        .get("expires_in")
        .and_then(|v| v.as_i64())
        .map(|secs| unix_now() + secs);

    // Reload-and-merge (EXT-13): re-read the file after the exchange so
    // unrelated settings saved meanwhile survive, and never overwrite a
    // refresh token that another refresher (e.g. another process) has
    // already rotated past the one we just used.
    let mut updated = NativePluginsConfig::load(data_dir);
    let mut winner_token: Option<String> = None;
    for pid in spec.plugin_ids {
        let Some(entry) = updated.plugins.get_mut(*pid) else {
            continue;
        };
        if entry.settings.get("auth_method").map(String::as_str) != Some("oauth2") {
            continue;
        }
        let stored_refresh = entry.settings.get("oauth_refresh_token").cloned();
        let stored_token = entry.settings.get("token").cloned();
        let rotated_elsewhere = stored_refresh.as_deref() != Some(refresh.as_str())
            && stored_token.as_deref() != Some(current.as_str());
        if rotated_elsewhere {
            if *pid == plugin_id {
                winner_token = stored_token;
            }
            continue;
        }
        entry.settings.insert("token".into(), new_access.clone());
        if let Some(ref rt) = new_refresh {
            entry
                .settings
                .insert("oauth_refresh_token".into(), rt.clone());
        }
        if let Some(ne) = new_exp {
            entry
                .settings
                .insert("oauth_expires_at".into(), ne.to_string());
        }
    }
    if let Some(winner) = winner_token {
        return Some(winner);
    }
    let _ = updated.save(data_dir);
    Some(new_access)
}

async fn exchange_token(
    token_url: &str,
    spec: &OAuthFamilySpec,
    creds: &OAuthAppCreds,
    base_params: &[(&str, &str)],
    code_verifier: Option<&str>,
) -> Result<serde_json::Value> {
    // EXT-15 (defence in depth): every token exchange validates its
    // destination before the client secret/code is sent.
    validate_oauth_endpoint(spec, token_url, "token")?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(25))
        .user_agent("PrimeCortex-OAuth/0.1")
        .build()
        .map_err(|e| PrimeCortexError::Tool(format!("oauth http client: {e}")))?;

    let mut form: Vec<(String, String)> = base_params
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    if let Some(cv) = code_verifier {
        form.push(("code_verifier".into(), cv.to_owned()));
    }
    if !spec.token_basic_auth {
        form.push(("client_id".into(), creds.client_id.clone()));
        if !creds.client_secret.is_empty() {
            form.push(("client_secret".into(), creds.client_secret.clone()));
        }
    }

    let mut req = client
        .post(token_url)
        .header("Accept", "application/json")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(encode_query_params(&form));

    if spec.token_basic_auth {
        let pair = format!("{}:{}", creds.client_id, creds.client_secret);
        req = req.header(
            "Authorization",
            format!("Basic {}", base64_std_encode(pair.as_bytes())),
        );
    }

    let resp = req
        .send()
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("OAuth token request failed: {e}")))?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    // EXT-16: errors carry only provider error fields, never raw bodies
    // (an error body can still contain token material).
    if !status.is_success() {
        let summary = serde_json::from_str::<serde_json::Value>(&body)
            .map(|v| oauth_error_summary(&v))
            .unwrap_or_else(|_| "unparseable error body".to_owned());
        return Err(PrimeCortexError::Tool(format!(
            "OAuth token exchange failed (HTTP {}): {summary}",
            status.as_u16()
        )));
    }
    serde_json::from_str::<serde_json::Value>(&body)
        .map_err(|e| PrimeCortexError::Tool(format!("invalid JSON from OAuth token endpoint: {e}")))
}

fn extract_access_token(v: &serde_json::Value) -> Option<String> {
    v.get("access_token")
        .and_then(|x| x.as_str())
        .or_else(|| {
            v.get("authed_user")
                .and_then(|u| u.get("access_token"))
                .and_then(|x| x.as_str())
        })
        .filter(|s| !s.trim().is_empty())
        .map(ToOwned::to_owned)
}

async fn fetch_atlassian_cloud_id(access_token: &str) -> Option<String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .ok()?;
    let resp = client
        .get("https://api.atlassian.com/oauth/token/accessible-resources")
        .header("Authorization", format!("Bearer {access_token}"))
        .header("Accept", "application/json")
        .send()
        .await
        .ok()?;
    let arr: serde_json::Value = resp.json().await.ok()?;
    arr.as_array()?
        .first()?
        .get("id")?
        .as_str()
        .map(ToOwned::to_owned)
}

/// Compute RFC 7636 PKCE `S256` challenge (`BASE64URL-ENCODE(SHA256(verifier))`).
#[must_use]
pub fn pkce_s256_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    base64url_no_pad(&digest)
}

fn base64url_no_pad(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((bytes.len() * 4).div_ceil(3));
    for chunk in bytes.chunks(3) {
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

fn base64_std_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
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
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn encode_query_params(params: &[(String, String)]) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{}={}", pct_encode(k), pct_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Atomically create & replace a secret-bearing file with `0o600` permissions on Unix
/// (zero TOCTOU window: created via `OpenOptionsExt::mode(0o600)` before writing, then renamed).
pub(crate) fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .map_err(|e| PrimeCortexError::Tool(format!("create dir {}: {e}", parent.display())))?;
    let tmp = parent.join(format!(
        ".{}.tmp.{}",
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("secret"),
        uuid::Uuid::new_v4().simple()
    ));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(&tmp)
        .map_err(|e| PrimeCortexError::Tool(format!("create private {}: {e}", tmp.display())))?;
    if let Err(e) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        let _ = std::fs::remove_file(&tmp);
        return Err(PrimeCortexError::Tool(format!(
            "write private {}: {e}",
            tmp.display()
        )));
    }
    drop(file);
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(PrimeCortexError::Tool(format!(
            "rename private {}: {e}",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Read one whole HTTP request (head plus `Content-Length` body).
    /// A single `read` is not enough: clients may write the head and
    /// the body separately, and under load the mock then saw only the
    /// head (the DCR test asserted on a body field and flaked).
    async fn read_http_request(sock: &mut tokio::net::TcpStream) -> String {
        let mut buf: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..pos]).to_ascii_lowercase();
                let body_len = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if buf.len() >= pos + 4 + body_len {
                    return String::from_utf8_lossy(&buf).into_owned();
                }
            }
            let n = sock.read(&mut chunk).await.expect("mock read");
            if n == 0 {
                return String::from_utf8_lossy(&buf).into_owned();
            }
            buf.extend_from_slice(&chunk[..n]);
        }
    }

    #[test]
    fn pkce_s256_matches_rfc7636_test_vector() {
        // RFC 7636 Appendix B exact test vector
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let expected = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert_eq!(pkce_s256_challenge(verifier), expected);
    }

    #[cfg(unix)]
    #[test]
    fn oauth_apps_save_uses_atomic_0600_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let td = std::env::temp_dir().join(format!("pc-oauth-perm-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&td).unwrap();
        let mut apps = OAuthAppsConfig::default();
        apps.apps.insert(
            "google".into(),
            OAuthAppCreds {
                client_id: "cid-123".into(),
                client_secret: "csec-xyz".into(),
                ..Default::default()
            },
        );
        apps.save(&td).unwrap();
        let meta = std::fs::metadata(OAuthAppsConfig::path(&td)).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        // Second save overwrites atomically and preserves 0o600
        apps.apps.get_mut("google").unwrap().client_secret = "csec-updated".into();
        apps.save(&td).unwrap();
        let meta2 = std::fs::metadata(OAuthAppsConfig::path(&td)).unwrap();
        assert_eq!(meta2.permissions().mode() & 0o777, 0o600);
        let reloaded = OAuthAppsConfig::load(&td);
        assert_eq!(reloaded.apps["google"].client_secret, "csec-updated");
        let _ = std::fs::remove_dir_all(&td);
    }

    #[test]
    fn google_and_microsoft_families_cover_all_workspace_plugins() {
        assert_eq!(
            oauth_family_for("google-drive").map(|f| f.family),
            Some("google")
        );
        assert_eq!(
            oauth_family_for("google-gmail").map(|f| f.family),
            Some("google")
        );
        assert_eq!(
            oauth_family_for("microsoft-outlook").map(|f| f.family),
            Some("microsoft")
        );
        assert_eq!(
            oauth_family_for("atlassian-jira").map(|f| f.family),
            Some("atlassian")
        );
        assert!(OAUTH_FAMILIES.len() >= 25);
    }

    #[tokio::test]
    async fn oauth_pkce_flow_callback_and_auto_refresh_against_local_mock() {
        // Spin up a local 127.0.0.1 mock OAuth token endpoint serving both code exchange & refresh
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for i in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let req = read_http_request(&mut sock).await;
                let body = if i == 0 {
                    assert!(req.contains("grant_type=authorization_code"));
                    assert!(req.contains("code_verifier="));
                    r#"{"access_token":"tok_initial_123","refresh_token":"ref_abc_456","expires_in":10}"#
                } else {
                    assert!(req.contains("grant_type=refresh_token"));
                    assert!(req.contains("refresh_token=ref_abc_456"));
                    r#"{"access_token":"tok_refreshed_999","expires_in":3600}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let td = std::env::temp_dir().join(format!("pc-oauth-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&td).unwrap();

        let mut apps = OAuthAppsConfig::default();
        apps.apps.insert(
            "google".into(),
            OAuthAppCreds {
                client_id: "test-client-id".into(),
                client_secret: "test-client-secret".into(),
                scopes: None,
                custom_authorize_url: Some("https://accounts.google.com/o/oauth2/v2/auth".into()),
                custom_token_url: Some(format!("http://{addr}/token")),
            },
        );
        apps.save(&td).unwrap();

        let flows = OAuthFlowStore::new();
        let started = flows
            .start_flow(
                &td,
                "google-drive",
                "http://127.0.0.1:8765/api/plugins/oauth/callback",
                true,
            )
            .unwrap();
        assert!(started.auth_url.contains("code_challenge_method=S256"));
        assert!(started.auth_url.contains("access_type=offline"));
        assert!(started.target_plugins.contains(&"google-gmail".to_owned()));
        assert!(started.target_plugins.contains(&"google-drive".to_owned()));

        let done = flows
            .complete_callback(
                &td,
                &started.state,
                "auth_code_xyz",
                &started.browser_binding,
            )
            .await
            .unwrap();
        assert!(done.has_refresh_token);
        assert_eq!(done.connected_plugins.len(), 6);

        // Because expires_in was 10s (< 60s window), ensure_fresh_oauth_token must auto-refresh!
        let fresh = ensure_fresh_oauth_token(&td, "google-drive").await;
        assert_eq!(fresh.as_deref(), Some("tok_refreshed_999"));
        // And Gmail in the same family also received the refreshed token!
        let gmail_cfg = NativePluginsConfig::load(&td);
        assert_eq!(
            gmail_cfg.get_setting("google-gmail", "token").as_deref(),
            Some("tok_refreshed_999")
        );

        server.await.unwrap();
        let _ = std::fs::remove_dir_all(&td);
    }

    #[tokio::test]
    async fn dcr_discovers_metadata_registers_client_and_saves_0600() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let base_srv = base.clone();

        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let req = read_http_request(&mut sock).await;
                let body = if req.contains("oauth-protected-resource") {
                    format!(r#"{{"authorization_servers":["{base_srv}"]}}"#)
                } else if req.contains("oauth-authorization-server") {
                    format!(
                        r#"{{"authorization_endpoint":"{base_srv}/auth","token_endpoint":"{base_srv}/tok","registration_endpoint":"{base_srv}/register"}}"#
                    )
                } else {
                    assert!(req.contains("\"PrimeCortex\""));
                    r#"{"client_id":"dcr_auto_cid_42","token_endpoint_auth_method":"none"}"#
                        .to_owned()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let td = std::env::temp_dir().join(format!("pc-dcr-test-{}", uuid::Uuid::new_v4()));
        let creds = register_dcr_against(
            &td,
            "notion",
            &base,
            "http://127.0.0.1:8765/api/plugins/oauth/callback",
        )
        .await
        .expect("dcr");
        assert_eq!(creds.client_id, "dcr_auto_cid_42");
        assert_eq!(
            creds.custom_authorize_url.as_deref(),
            Some(format!("{base}/auth").as_str())
        );
        assert_eq!(
            creds.custom_token_url.as_deref(),
            Some(format!("{base}/tok").as_str())
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(OAuthAppsConfig::path(&td))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        server.await.unwrap();
        let _ = std::fs::remove_dir_all(&td);
    }

    fn temp_data_dir(tag: &str) -> PathBuf {
        let td = std::env::temp_dir().join(format!(
            "pc-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&td).expect("mkdir");
        td
    }

    fn save_google_app(td: &Path, authorize: Option<String>, token: Option<String>) {
        let mut apps = OAuthAppsConfig::default();
        apps.apps.insert(
            "google".into(),
            OAuthAppCreds {
                client_id: "test-client-id".into(),
                client_secret: "test-client-secret".into(),
                scopes: None,
                custom_authorize_url: authorize,
                custom_token_url: token,
            },
        );
        apps.save(td).expect("save apps");
    }

    /// Loopback mock token endpoint: replies `body` (fixed status text) to
    /// each of `n` requests; returns (base_url, request-count handle).
    async fn mock_token_endpoint_fixed(
        status_line: &str,
        body: String,
        n: usize,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let count = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&count);
        let status = status_line.to_owned();
        tokio::spawn(async move {
            for _ in 0..n {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                seen.fetch_add(1, Ordering::SeqCst);
                let _req = read_http_request(&mut sock).await;
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        (format!("http://{addr}/token"), count)
    }

    #[test]
    fn ext15_start_flow_rejects_non_provider_authorize_endpoint() {
        let td = temp_data_dir("ext15");
        save_google_app(&td, Some("http://attacker.example/authorize".into()), None);
        let flows = OAuthFlowStore::new();
        let err = flows
            .start_flow(&td, "google-drive", "http://127.0.0.1:8765/cb", false)
            .expect_err("plain-http off-provider authorize URL must be rejected");
        assert!(
            err.to_string().contains("endpoint"),
            "endpoint validation error expected, got: {err}"
        );
        let _ = std::fs::remove_dir_all(&td);
    }

    #[tokio::test]
    async fn ext16_token_error_never_leaks_raw_token_response() {
        let td = temp_data_dir("ext16");
        let (token_url, _seen) = mock_token_endpoint_fixed(
            "200 OK",
            r#"{"refresh_token":"rt-secret-must-not-leak-123","id_token":"id-secret-456"}"#
                .to_owned(),
            1,
        )
        .await;
        save_google_app(&td, None, Some(token_url));
        let flows = OAuthFlowStore::new();
        let started = flows
            .start_flow(&td, "google-drive", "http://127.0.0.1:8765/cb", true)
            .expect("start");
        let err = flows
            .complete_callback(&td, &started.state, "code123", &started.browser_binding)
            .await
            .expect_err("missing access_token must error");
        let msg = err.to_string();
        assert!(
            !msg.contains("rt-secret") && !msg.contains("id-secret"),
            "raw token material leaked into error: {msg}"
        );
        let _ = std::fs::remove_dir_all(&td);
    }

    #[tokio::test]
    async fn ext13_parallel_refresh_with_rotating_token_is_single_flight() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let td = temp_data_dir("ext13");
        // Mock token endpoint with a rotating refresh token: only the
        // current refresh token is accepted, each success rotates it.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let current = Arc::new(std::sync::Mutex::new("rt-1".to_owned()));
        let refreshes = Arc::new(AtomicUsize::new(0));
        let server = {
            let current = Arc::clone(&current);
            let refreshes = Arc::clone(&refreshes);
            tokio::spawn(async move {
                for _ in 0..4 {
                    let Ok((mut sock, _)) = listener.accept().await else {
                        return;
                    };
                    let req = read_http_request(&mut sock).await;
                    let (status, body) = {
                        let mut cur = current.lock().expect("lock");
                        if req.contains("refresh_token=rt-1") && *cur == "rt-1" {
                            refreshes.fetch_add(1, Ordering::SeqCst);
                            *cur = "rt-2".into();
                            (
                                "200 OK",
                                r#"{"access_token":"tok-2","refresh_token":"rt-2","expires_in":3600}"#
                                    .to_owned(),
                            )
                        } else {
                            ("400 Bad Request", r#"{"error":"invalid_grant"}"#.to_owned())
                        }
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            })
        };
        save_google_app(&td, None, Some(format!("http://{addr}/token")));
        // Seed an expired oauth2 google-drive entry (expires_at in the past).
        let mut cfg = NativePluginsConfig::load(&td);
        let entry = cfg.plugins.entry("google-drive".into()).or_default();
        entry.enabled = true;
        entry.settings.insert("token".into(), "tok-1".into());
        entry.settings.insert("auth_method".into(), "oauth2".into());
        entry
            .settings
            .insert("oauth_refresh_token".into(), "rt-1".into());
        entry.settings.insert("oauth_expires_at".into(), "0".into());
        cfg.save(&td).expect("save cfg");

        let (a, b) = tokio::join!(
            ensure_fresh_oauth_token(&td, "google-drive"),
            ensure_fresh_oauth_token(&td, "google-drive"),
        );
        server.abort();
        assert_eq!(a.as_deref(), Some("tok-2"), "first caller: {a:?}");
        assert_eq!(b.as_deref(), Some("tok-2"), "second caller: {b:?}");
        assert_eq!(
            refreshes.load(Ordering::SeqCst),
            1,
            "rotating refresh token must be exchanged exactly once"
        );
        let _ = std::fs::remove_dir_all(&td);
    }

    #[tokio::test]
    async fn ext14_callback_requires_the_starting_browser_binding() {
        let td = temp_data_dir("ext14");
        let (token_url, _seen) = mock_token_endpoint_fixed(
            "200 OK",
            r#"{"access_token":"tok-ok","expires_in":3600}"#.to_owned(),
            1,
        )
        .await;
        save_google_app(&td, None, Some(token_url));
        let flows = OAuthFlowStore::new();
        let started = flows
            .start_flow(&td, "google-drive", "http://127.0.0.1:8765/cb", true)
            .expect("start");
        // Attacker browser (no binding cookie from the starting browser):
        // completion must fail even with the correct state+code, and the
        // flow must survive for the legitimate browser.
        let res = flows
            .complete_callback(&td, &started.state, "code123", "")
            .await;
        assert!(
            res.is_err(),
            "bare callback without browser binding must fail: {res:?}"
        );
        let res = flows
            .complete_callback(&td, &started.state, "code123", "attacker-binding")
            .await;
        assert!(res.is_err(), "wrong binding must fail: {res:?}");
        // The starting browser presents its binding and completes.
        let done = flows
            .complete_callback(&td, &started.state, "code123", &started.browser_binding)
            .await
            .expect("bound callback completes");
        assert_eq!(done.family, "google");
        let _ = std::fs::remove_dir_all(&td);
    }

    #[test]
    fn ext26_client_id_hint_is_char_boundary_safe() {
        let td = temp_data_dir("ext26");
        let client_id = format!("12345{}", "é".repeat(10));
        let mut apps = OAuthAppsConfig::default();
        apps.apps.insert(
            "google".into(),
            OAuthAppCreds {
                client_id: client_id.clone(),
                client_secret: String::new(),
                scopes: None,
                custom_authorize_url: None,
                custom_token_url: None,
            },
        );
        apps.save(&td).expect("save apps");
        let views = list_oauth_family_views(&td);
        let google = views.iter().find(|v| v.family == "google").expect("google");
        let hint = google.client_id_hint.clone().expect("hint");
        let first12: String = client_id.chars().take(12).collect();
        assert_eq!(hint, format!("{first12}…"));
        let _ = std::fs::remove_dir_all(&td);
    }

    #[test]
    fn ext35_single_plugin_connect_requests_only_that_plugins_scopes() {
        let td = temp_data_dir("ext35");
        save_google_app(&td, None, None);
        let flows = OAuthFlowStore::new();
        let started = flows
            .start_flow(&td, "google-calendar", "http://127.0.0.1:8765/cb", false)
            .expect("start calendar-only flow");
        assert!(
            started.auth_url.contains("calendar"),
            "calendar scope expected: {}",
            started.auth_url
        );
        assert!(
            !started.auth_url.contains("gmail"),
            "gmail scope must not be requested for a calendar-only connect: {}",
            started.auth_url
        );
        assert!(
            !started.auth_url.contains("spreadsheets"),
            "sheets scope must not be requested: {}",
            started.auth_url
        );
        let _ = std::fs::remove_dir_all(&td);
    }

    #[test]
    fn ext36_pending_flow_cap_rejects_excess_starts() {
        let td = temp_data_dir("ext36cap");
        save_google_app(&td, None, None);
        let flows = OAuthFlowStore::new();
        {
            let mut guard = flows.flows.lock().expect("lock");
            for i in 0..32 {
                let state = format!("seeded-state-{i}");
                guard.insert(
                    state.clone(),
                    PendingOAuthFlow {
                        state,
                        family: "google".into(),
                        target_plugins: vec!["google-drive".into()],
                        redirect_uri: "http://127.0.0.1:8765/cb".into(),
                        code_verifier: "verifier".into(),
                        created_at_unix: unix_now(),
                        browser_binding_hash: "seeded-binding-hash".into(),
                    },
                );
            }
        }
        let err = flows
            .start_flow(&td, "google-drive", "http://127.0.0.1:8765/cb", false)
            .expect_err("33rd pending flow must be rejected");
        assert!(
            err.to_string().contains("pending"),
            "cap error expected, got: {err}"
        );
        let _ = std::fs::remove_dir_all(&td);
    }

    #[test]
    fn ext36_poisoned_flow_lock_does_not_silently_drop_flow() {
        let td = temp_data_dir("ext36poison");
        save_google_app(&td, None, None);
        let flows = Arc::new(OAuthFlowStore::new());
        let poisoner = Arc::clone(&flows);
        let handle = std::thread::spawn(move || {
            let _guard = poisoner.flows.lock().expect("lock");
            panic!("synthetic poison");
        });
        let _ = handle.join();
        let started = flows
            .start_flow(&td, "google-drive", "http://127.0.0.1:8765/cb", false)
            .expect("start after poison must recover or fail honestly, not fake");
        let stored = flows
            .flows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&started.state);
        assert!(stored, "flow must actually be stored after lock recovery");
        let _ = std::fs::remove_dir_all(&td);
    }

    #[test]
    fn ext15_endpoint_validation_allows_provider_and_loopback_only() {
        let google = oauth_family_for("google").expect("google");
        for ok in [
            "https://oauth2.googleapis.com/token",
            "https://accounts.google.com/o/oauth2/v2/auth",
            "http://127.0.0.1:9999/token",
            "http://localhost:9999/token",
        ] {
            assert!(
                validate_oauth_endpoint(google, ok, "token").is_ok(),
                "must allow {ok}"
            );
        }
        for bad in [
            "http://oauth2.googleapis.com/token",
            "https://google.com.evil.example/token",
            "https://evilgoogleapis.example/token",
            "https://user:pass@oauth2.googleapis.com/token",
            "ftp://oauth2.googleapis.com/token",
        ] {
            assert!(
                validate_oauth_endpoint(google, bad, "token").is_err(),
                "must reject {bad}"
            );
        }
    }

    #[test]
    fn ext35_scope_mapping_is_per_plugin_with_family_baseline() {
        let google = oauth_family_for("google").expect("google");
        let cal =
            scopes_for_targets(google, &["google-calendar".to_owned()]).expect("calendar scopes");
        assert!(cal.contains("calendar"), "{cal}");
        assert!(!cal.contains("gmail"), "{cal}");
        assert!(cal.contains("openid"), "baseline kept: {cal}");
        let single = oauth_family_for("slack").expect("slack");
        assert!(scopes_for_targets(single, &["slack".to_owned()]).is_none());
    }
}
