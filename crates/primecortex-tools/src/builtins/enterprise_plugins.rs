//! Native Pure-Rust Enterprise Plugins (Top-50 Global SaaS, Cloud & Business Platforms).
//!
//! Zero MCP sidecars, zero Python/Node dependencies — every connector speaks the
//! platform's real HTTPS REST or GraphQL API directly via `reqwest`, persists
//! credentials with `0o600` permissions in `<data_dir>/native-plugins.json`,
//! masks secrets in UI views, and returns honest errors when unconfigured.

use super::native_plugins::{
    NativePluginEntry, NativePluginSpec, NativePluginsConfig, PluginFieldSpec,
};
use crate::{Tool, ToolContext, ToolRegistry};
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Authentication scheme used by an enterprise connector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuthScheme {
    /// `Authorization: Bearer <token>`
    Bearer,
    /// `Authorization: Basic base64(<email_or_user>:<token>)` (Jira, Confluence, Zendesk, Twilio, etc.)
    BasicPair {
        user_key: &'static str,
        pass_key: &'static str,
    },
    /// `Authorization: Basic base64(<api_key>:)` (Stripe, etc.)
    BasicApiKey { key_field: &'static str },
    /// Single custom header `<header_name>: <token>` (Figma `X-Figma-Token`, etc.)
    SingleHeader {
        header: &'static str,
        key_field: &'static str,
    },
    /// Dual custom headers (Datadog `DD-API-KEY` + `DD-APPLICATION-KEY`, Supabase `apikey` + `Bearer`, etc.)
    DualHeader {
        h1: &'static str,
        k1: &'static str,
        h2: &'static str,
        k2: &'static str,
        h2_bearer: bool,
    },
    /// Query-string key pair (Trello `key=...&token=...`)
    QueryPair {
        q1: &'static str,
        k1: &'static str,
        q2: &'static str,
        k2: &'static str,
    },
}

/// Static action definition exposed as a native tool (`<tool_prefix>.<action>`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct ConnectorAction {
    pub suffix: &'static str,
    pub method: &'static str,
    pub path_template: &'static str,
    pub description: &'static str,
    pub mutates: bool,
    pub query_param: Option<&'static str>,
    pub is_graphql: bool,
}

/// Static definition of one native Pure-Rust enterprise plugin.
#[derive(Debug, Clone, Copy)]
pub(crate) struct EnterprisePluginDef {
    pub id: &'static str,
    pub tool_prefix: &'static str,
    pub name: &'static str,
    pub category: &'static str,
    pub description: &'static str,
    pub default_base_url: &'static str,
    pub base_url_field: Option<&'static str>,
    pub auth: AuthScheme,
    pub extra_headers: &'static [(&'static str, &'static str)],
    pub test_path: &'static str,
    pub fields: &'static [(&'static str, &'static str, &'static str, bool)],
    pub actions: &'static [ConnectorAction],
}

const F_TOKEN: &[(&str, &str, &str, bool)] =
    &[("token", "OAuth / API Access Token", "Bearer token...", true)];
const F_TENANT_TOKEN: &[(&str, &str, &str, bool)] = &[
    (
        "base_url",
        "Instance / Tenant Base URL",
        "https://your-org.example.com",
        false,
    ),
    ("token", "API / OAuth Token", "Bearer token...", true),
];
const F_EMAIL_TOKEN: &[(&str, &str, &str, bool)] = &[
    (
        "base_url",
        "Workspace Base URL",
        "https://your-company.atlassian.net",
        false,
    ),
    ("email", "Account Email", "you@company.com", false),
    ("token", "API Token", "ATATT3x...", true),
];

/// All 42 enterprise connectors (combined with the 14 core plugins in `native_plugins.rs` = 56 native Pure-Rust plugins!).
pub(crate) const ENTERPRISE_PLUGINS: &[EnterprisePluginDef] = &[
    // --- Google Workspace & Cloud (6) ---
    EnterprisePluginDef {
        id: "google-gmail",
        tool_prefix: "gmail",
        name: "Google Gmail",
        category: "Google Workspace",
        description: "Search, read, and send emails via the official Gmail REST API v1.",
        default_base_url: "https://gmail.googleapis.com/gmail/v1",
        base_url_field: None,
        auth: AuthScheme::Bearer,
        extra_headers: &[],
        test_path: "/users/me/profile",
        fields: F_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "search",
                method: "GET",
                path_template: "/users/me/messages",
                description: "Search Gmail messages (pass query `q`, e.g. `is:unread from:boss`).",
                mutates: false,
                query_param: Some("q"),
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "read",
                method: "GET",
                path_template: "/users/me/messages/{id}",
                description: "Read a Gmail message by `id`.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "send",
                method: "POST",
                path_template: "/users/me/messages/send",
                description: "Send a Gmail message (body `{raw: base64url_rfc2822}`).",
                mutates: true,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "google-drive",
        tool_prefix: "gdrive",
        name: "Google Drive",
        category: "Google Workspace",
        description: "Search, list, and inspect files and folders via Google Drive API v3.",
        default_base_url: "https://www.googleapis.com/drive/v3",
        base_url_field: None,
        auth: AuthScheme::Bearer,
        extra_headers: &[],
        test_path: "/about?fields=user",
        fields: F_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "search",
                method: "GET",
                path_template: "/files?fields=files(id,name,mimeType,modifiedTime,webViewLink)",
                description: "Search Google Drive files using Drive query `q`.",
                mutates: false,
                query_param: Some("q"),
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "get_file",
                method: "GET",
                path_template: "/files/{id}?fields=id,name,mimeType,size,modifiedTime,webViewLink",
                description: "Fetch Google Drive file metadata by `id`.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "google-calendar",
        tool_prefix: "gcal",
        name: "Google Calendar",
        category: "Google Workspace",
        description: "List and create events via Google Calendar REST API v3.",
        default_base_url: "https://www.googleapis.com/calendar/v3",
        base_url_field: None,
        auth: AuthScheme::Bearer,
        extra_headers: &[],
        test_path: "/users/me/calendarList?maxResults=1",
        fields: F_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "events",
                method: "GET",
                path_template: "/calendars/primary/events?singleEvents=true&orderBy=startTime",
                description: "List or search Google Calendar events (`q` optional).",
                mutates: false,
                query_param: Some("q"),
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "create_event",
                method: "POST",
                path_template: "/calendars/primary/events",
                description: "Create a Google Calendar event (pass JSON `body` with summary/start/end).",
                mutates: true,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "google-docs",
        tool_prefix: "gdocs",
        name: "Google Docs",
        category: "Google Workspace",
        description: "Read and batch-update Google Docs documents via Docs API v1.",
        default_base_url: "https://docs.googleapis.com/v1",
        base_url_field: None,
        auth: AuthScheme::Bearer,
        extra_headers: &[],
        test_path: "/documents",
        fields: F_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "get",
                method: "GET",
                path_template: "/documents/{id}",
                description: "Read a Google Doc structure and text by document `id`.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "update",
                method: "POST",
                path_template: "/documents/{id}:batchUpdate",
                description: "Apply Google Docs `batchUpdate` requests to document `id`.",
                mutates: true,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "google-sheets",
        tool_prefix: "gsheets",
        name: "Google Sheets",
        category: "Google Workspace",
        description: "Read and append spreadsheet ranges via Google Sheets API v4.",
        default_base_url: "https://sheets.googleapis.com/v4",
        base_url_field: None,
        auth: AuthScheme::Bearer,
        extra_headers: &[],
        test_path: "/spreadsheets",
        fields: F_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "get_range",
                method: "GET",
                path_template: "/spreadsheets/{id}/values/{range}",
                description: "Read cell values from spreadsheet `id` and A1 `range`.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "append",
                method: "POST",
                path_template: "/spreadsheets/{id}/values/{range}:append?valueInputOption=USER_ENTERED",
                description: "Append rows (`body: {values: [[...]]}`) to spreadsheet `id` and `range`.",
                mutates: true,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "google-cloud",
        tool_prefix: "gcp",
        name: "Google Cloud Platform",
        category: "Cloud & Infra",
        description: "Inspect GCP projects and call Google Cloud REST APIs with OAuth bearer credentials.",
        default_base_url: "https://cloudresourcemanager.googleapis.com/v3",
        base_url_field: Some("base_url"),
        auth: AuthScheme::Bearer,
        extra_headers: &[],
        test_path: "/projects",
        fields: F_TENANT_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "projects",
                method: "GET",
                path_template: "/projects",
                description: "List accessible Google Cloud projects.",
                mutates: false,
                query_param: Some("query"),
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "request",
                method: "POST",
                path_template: "/{path}",
                description: "Invoke a GCP REST endpoint at `path`.",
                mutates: true,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    // --- Microsoft 365 & Azure (5) ---
    EnterprisePluginDef {
        id: "microsoft-outlook",
        tool_prefix: "outlook",
        name: "Microsoft Outlook (365)",
        category: "Microsoft 365",
        description: "Search, read, and send Outlook / Exchange Online mail via Microsoft Graph v1.0.",
        default_base_url: "https://graph.microsoft.com/v1.0",
        base_url_field: None,
        auth: AuthScheme::Bearer,
        extra_headers: &[],
        test_path: "/me?$select=displayName,mail",
        fields: F_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "messages",
                method: "GET",
                path_template: "/me/messages?$top=20&$select=id,subject,from,receivedDateTime,bodyPreview",
                description: "List or search Outlook messages via Graph API.",
                mutates: false,
                query_param: Some("$search"),
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "send",
                method: "POST",
                path_template: "/me/sendMail",
                description: "Send an Outlook email (`body: {message: {subject, body, toRecipients}}`).",
                mutates: true,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "microsoft-teams",
        tool_prefix: "msteams",
        name: "Microsoft Teams",
        category: "Microsoft 365",
        description: "List joined Teams/channels and post messages via Microsoft Graph v1.0.",
        default_base_url: "https://graph.microsoft.com/v1.0",
        base_url_field: None,
        auth: AuthScheme::Bearer,
        extra_headers: &[],
        test_path: "/me/joinedTeams?$select=id,displayName",
        fields: F_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "teams",
                method: "GET",
                path_template: "/me/joinedTeams?$select=id,displayName,description",
                description: "List Microsoft Teams joined by the authenticated user.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "post_message",
                method: "POST",
                path_template: "/teams/{team_id}/channels/{channel_id}/messages",
                description: "Post a message to a Microsoft Teams channel.",
                mutates: true,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "microsoft-onedrive",
        tool_prefix: "onedrive",
        name: "Microsoft OneDrive",
        category: "Microsoft 365",
        description: "Browse and search OneDrive files and folders via Microsoft Graph v1.0.",
        default_base_url: "https://graph.microsoft.com/v1.0",
        base_url_field: None,
        auth: AuthScheme::Bearer,
        extra_headers: &[],
        test_path: "/me/drive?$select=id,driveType,owner",
        fields: F_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "list_root",
                method: "GET",
                path_template: "/me/drive/root/children?$select=id,name,size,webUrl,lastModifiedDateTime",
                description: "List top-level OneDrive files and folders.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "search",
                method: "GET",
                path_template: "/me/drive/root/search(q='{q}')",
                description: "Search OneDrive files by query `q`.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "microsoft-sharepoint",
        tool_prefix: "sharepoint",
        name: "Microsoft SharePoint",
        category: "Microsoft 365",
        description: "Search SharePoint sites, lists, and document libraries via Microsoft Graph.",
        default_base_url: "https://graph.microsoft.com/v1.0",
        base_url_field: None,
        auth: AuthScheme::Bearer,
        extra_headers: &[],
        test_path: "/sites?search=*&$top=5",
        fields: F_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "sites",
                method: "GET",
                path_template: "/sites?$top=20",
                description: "Search SharePoint sites (`search` query).",
                mutates: false,
                query_param: Some("search"),
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "lists",
                method: "GET",
                path_template: "/sites/{id}/lists",
                description: "List SharePoint lists for site `id`.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "microsoft-azure-devops",
        tool_prefix: "azdo",
        name: "Microsoft Azure DevOps",
        category: "Developer",
        description: "Query Azure DevOps projects, repositories, pipelines, and work items via REST API.",
        default_base_url: "https://dev.azure.com",
        base_url_field: Some("base_url"),
        auth: AuthScheme::BasicPair {
            user_key: "user",
            pass_key: "token",
        },
        extra_headers: &[],
        test_path: "/_apis/projects?api-version=7.1",
        fields: &[
            (
                "base_url",
                "Organization URL",
                "https://dev.azure.com/your-org",
                false,
            ),
            (
                "user",
                "Username (optional, leave empty for PAT)",
                "",
                false,
            ),
            ("token", "Personal Access Token (PAT)", "pat_...", true),
        ],
        actions: &[
            ConnectorAction {
                suffix: "projects",
                method: "GET",
                path_template: "/_apis/projects?api-version=7.1",
                description: "List Azure DevOps projects.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "wiql",
                method: "POST",
                path_template: "/{project}/_apis/wit/wiql?api-version=7.1",
                description: "Run an Azure DevOps WIQL work-item query (`body: {query: 'SELECT ...'}`).",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    // --- Atlassian Suite (3) ---
    EnterprisePluginDef {
        id: "atlassian-jira",
        tool_prefix: "jira",
        name: "Atlassian Jira",
        category: "Project Management",
        description: "Search JQL issues, inspect details, and create Jira tickets via REST API v3.",
        default_base_url: "https://example.atlassian.net",
        base_url_field: Some("base_url"),
        auth: AuthScheme::BasicPair {
            user_key: "email",
            pass_key: "token",
        },
        extra_headers: &[("Accept", "application/json")],
        test_path: "/rest/api/3/myself",
        fields: F_EMAIL_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "search",
                method: "GET",
                path_template: "/rest/api/3/search/jql",
                description: "Search Jira issues with JQL (`q` -> `jql`).",
                mutates: false,
                query_param: Some("jql"),
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "get_issue",
                method: "GET",
                path_template: "/rest/api/3/issue/{id}",
                description: "Get a Jira issue by key or ID (e.g. `ENG-42`).",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "create_issue",
                method: "POST",
                path_template: "/rest/api/3/issue",
                description: "Create a Jira issue (`body: {fields: {project, summary, issuetype}}`).",
                mutates: true,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "atlassian-confluence",
        tool_prefix: "confluence",
        name: "Atlassian Confluence",
        category: "Knowledge & Docs",
        description: "Search wiki pages via CQL, read content, and publish pages via Confluence REST API.",
        default_base_url: "https://example.atlassian.net/wiki",
        base_url_field: Some("base_url"),
        auth: AuthScheme::BasicPair {
            user_key: "email",
            pass_key: "token",
        },
        extra_headers: &[("Accept", "application/json")],
        test_path: "/api/v2/spaces?limit=5",
        fields: F_EMAIL_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "search",
                method: "GET",
                path_template: "/rest/api/content/search",
                description: "Search Confluence pages using CQL (`q` -> `cql`).",
                mutates: false,
                query_param: Some("cql"),
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "get_page",
                method: "GET",
                path_template: "/api/v2/pages/{id}?body-format=storage",
                description: "Read a Confluence page by `id`.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "create_page",
                method: "POST",
                path_template: "/api/v2/pages",
                description: "Create a Confluence page (`body: {spaceId, title, body}`).",
                mutates: true,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "atlassian-bitbucket",
        tool_prefix: "bitbucket",
        name: "Atlassian Bitbucket",
        category: "Developer",
        description: "List repositories and pull requests via Bitbucket Cloud REST API 2.0.",
        default_base_url: "https://api.bitbucket.org/2.0",
        base_url_field: None,
        auth: AuthScheme::Bearer,
        extra_headers: &[],
        test_path: "/user",
        fields: F_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "repos",
                method: "GET",
                path_template: "/repositories/{workspace}",
                description: "List Bitbucket repositories in `workspace`.",
                mutates: false,
                query_param: Some("q"),
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "prs",
                method: "GET",
                path_template: "/repositories/{workspace}/{repo}/pullrequests",
                description: "List Bitbucket pull requests for `workspace`/`repo`.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    // --- Developer, Cloud & DevOps (8) ---
    EnterprisePluginDef {
        id: "gitlab",
        tool_prefix: "gitlab",
        name: "GitLab",
        category: "Developer",
        description: "Manage GitLab projects, issues, merge requests, and CI pipelines (Cloud or Self-Hosted).",
        default_base_url: "https://gitlab.com/api/v4",
        base_url_field: Some("base_url"),
        auth: AuthScheme::SingleHeader {
            header: "PRIVATE-TOKEN",
            key_field: "token",
        },
        extra_headers: &[],
        test_path: "/user",
        fields: F_TENANT_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "projects",
                method: "GET",
                path_template: "/projects?membership=true&per_page=25",
                description: "List or search GitLab projects.",
                mutates: false,
                query_param: Some("search"),
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "issues",
                method: "GET",
                path_template: "/projects/{id}/issues?per_page=25",
                description: "List issues for GitLab project `id`.",
                mutates: false,
                query_param: Some("search"),
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "create_issue",
                method: "POST",
                path_template: "/projects/{id}/issues",
                description: "Create a GitLab issue in project `id`.",
                mutates: true,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "aws",
        tool_prefix: "aws",
        name: "Amazon Web Services (AWS)",
        category: "Cloud & Infra",
        description: "Query AWS REST/API Gateway endpoints and Cloud Control / S3 compatible HTTP APIs.",
        default_base_url: "https://sts.amazonaws.com",
        base_url_field: Some("base_url"),
        auth: AuthScheme::Bearer,
        extra_headers: &[],
        test_path: "/",
        fields: &[
            (
                "base_url",
                "AWS Endpoint / Gateway URL",
                "https://...",
                false,
            ),
            ("region", "AWS Region", "eu-central-1", false),
            ("token", "Bearer / Session Token", "token...", true),
        ],
        actions: &[
            ConnectorAction {
                suffix: "get",
                method: "GET",
                path_template: "/{path}",
                description: "GET request against configured AWS endpoint `path`.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "post",
                method: "POST",
                path_template: "/{path}",
                description: "POST JSON payload to configured AWS endpoint `path`.",
                mutates: true,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "cloudflare",
        tool_prefix: "cloudflare",
        name: "Cloudflare",
        category: "Cloud & Infra",
        description: "Manage Cloudflare zones, DNS records, Workers, and Zero Trust via API v4.",
        default_base_url: "https://api.cloudflare.com/client/v4",
        base_url_field: None,
        auth: AuthScheme::Bearer,
        extra_headers: &[],
        test_path: "/user/tokens/verify",
        fields: F_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "zones",
                method: "GET",
                path_template: "/zones",
                description: "List Cloudflare zones (optional `q` domain name filter).",
                mutates: false,
                query_param: Some("name"),
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "dns_records",
                method: "GET",
                path_template: "/zones/{zone_id}/dns_records",
                description: "List DNS records in Cloudflare `zone_id`.",
                mutates: false,
                query_param: Some("name"),
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "create_dns",
                method: "POST",
                path_template: "/zones/{zone_id}/dns_records",
                description: "Create a DNS record in Cloudflare `zone_id`.",
                mutates: true,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "vercel",
        tool_prefix: "vercel",
        name: "Vercel",
        category: "Cloud & Infra",
        description: "Inspect Vercel projects, deployments, and domains via Vercel REST API.",
        default_base_url: "https://api.vercel.com",
        base_url_field: None,
        auth: AuthScheme::Bearer,
        extra_headers: &[],
        test_path: "/v2/user",
        fields: F_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "projects",
                method: "GET",
                path_template: "/v9/projects",
                description: "List Vercel projects.",
                mutates: false,
                query_param: Some("search"),
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "deployments",
                method: "GET",
                path_template: "/v6/deployments?limit=20",
                description: "List recent Vercel deployments.",
                mutates: false,
                query_param: Some("projectId"),
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "netlify",
        tool_prefix: "netlify",
        name: "Netlify",
        category: "Cloud & Infra",
        description: "List Netlify sites, deploys, and trigger builds via Netlify API v1.",
        default_base_url: "https://api.netlify.com/api/v1",
        base_url_field: None,
        auth: AuthScheme::Bearer,
        extra_headers: &[],
        test_path: "/user",
        fields: F_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "sites",
                method: "GET",
                path_template: "/sites",
                description: "List Netlify sites.",
                mutates: false,
                query_param: Some("name"),
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "deploys",
                method: "GET",
                path_template: "/sites/{site_id}/deploys",
                description: "List recent deploys for Netlify `site_id`.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "docker-hub",
        tool_prefix: "dockerhub",
        name: "Docker Hub & Registry",
        category: "Cloud & Infra",
        description: "Inspect Docker Hub namespaces, repositories, and image tags via Registry REST v2.",
        default_base_url: "https://hub.docker.com/v2",
        base_url_field: Some("base_url"),
        auth: AuthScheme::Bearer,
        extra_headers: &[],
        test_path: "/user/",
        fields: F_TENANT_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "repos",
                method: "GET",
                path_template: "/namespaces/{namespace}/repositories/?page_size=25",
                description: "List Docker repositories in `namespace`.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "tags",
                method: "GET",
                path_template: "/namespaces/{namespace}/repositories/{repo}/tags/?page_size=25",
                description: "List tags for `namespace`/`repo`.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "kubernetes",
        tool_prefix: "k8s",
        name: "Kubernetes API",
        category: "Cloud & Infra",
        description: "Inspect Pods, Deployments, Services, and logs directly against a Kubernetes API server.",
        default_base_url: "https://127.0.0.1:6443",
        base_url_field: Some("base_url"),
        auth: AuthScheme::Bearer,
        extra_headers: &[],
        test_path: "/version",
        fields: F_TENANT_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "pods",
                method: "GET",
                path_template: "/api/v1/namespaces/{namespace}/pods",
                description: "List Pods in Kubernetes `namespace`.",
                mutates: false,
                query_param: Some("labelSelector"),
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "deployments",
                method: "GET",
                path_template: "/apis/apps/v1/namespaces/{namespace}/deployments",
                description: "List Deployments in Kubernetes `namespace`.",
                mutates: false,
                query_param: Some("labelSelector"),
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "pod_logs",
                method: "GET",
                path_template: "/api/v1/namespaces/{namespace}/pods/{pod}/log?tailLines=100",
                description: "Read last 100 log lines of `pod` in `namespace`.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "terraform-cloud",
        tool_prefix: "terraform",
        name: "HashiCorp Terraform Cloud",
        category: "Cloud & Infra",
        description: "Inspect Terraform workspaces, state runs, and plans via HCP Terraform API v2.",
        default_base_url: "https://app.terraform.io/api/v2",
        base_url_field: Some("base_url"),
        auth: AuthScheme::Bearer,
        extra_headers: &[("Content-Type", "application/vnd.api+json")],
        test_path: "/account/details",
        fields: F_TENANT_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "workspaces",
                method: "GET",
                path_template: "/organizations/{org}/workspaces",
                description: "List Terraform workspaces in `org`.",
                mutates: false,
                query_param: Some("search[name]"),
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "runs",
                method: "GET",
                path_template: "/workspaces/{workspace_id}/runs",
                description: "List recent runs for `workspace_id`.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    // --- Observability & Incident Response (5) ---
    EnterprisePluginDef {
        id: "datadog",
        tool_prefix: "datadog",
        name: "Datadog",
        category: "Observability",
        description: "Query Datadog monitors, alerts, and logs via Datadog REST API v1/v2.",
        default_base_url: "https://api.datadoghq.eu",
        base_url_field: Some("base_url"),
        auth: AuthScheme::DualHeader {
            h1: "DD-API-KEY",
            k1: "api_key",
            h2: "DD-APPLICATION-KEY",
            k2: "app_key",
            h2_bearer: false,
        },
        extra_headers: &[],
        test_path: "/api/v1/validate",
        fields: &[
            (
                "base_url",
                "Datadog Site API URL",
                "https://api.datadoghq.eu",
                false,
            ),
            ("api_key", "DD-API-KEY", "dd_api_...", true),
            ("app_key", "DD-APPLICATION-KEY", "dd_app_...", true),
        ],
        actions: &[
            ConnectorAction {
                suffix: "monitors",
                method: "GET",
                path_template: "/api/v1/monitor",
                description: "List Datadog monitors (optional `q` -> `name` filter).",
                mutates: false,
                query_param: Some("name"),
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "logs_search",
                method: "POST",
                path_template: "/api/v2/logs/events/search",
                description: "Search Datadog logs (`body: {filter: {query, from, to}}`).",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "grafana",
        tool_prefix: "grafana",
        name: "Grafana",
        category: "Observability",
        description: "Search Grafana dashboards, alerts, and datasources via Grafana HTTP API.",
        default_base_url: "https://grafana.example.com",
        base_url_field: Some("base_url"),
        auth: AuthScheme::Bearer,
        extra_headers: &[],
        test_path: "/api/org",
        fields: F_TENANT_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "dashboards",
                method: "GET",
                path_template: "/api/search?type=dash-db",
                description: "Search Grafana dashboards (`q` -> `query`).",
                mutates: false,
                query_param: Some("query"),
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "alerts",
                method: "GET",
                path_template: "/api/v1/provisioning/alert-rules",
                description: "List Grafana alert rules.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "sentry",
        tool_prefix: "sentry",
        name: "Sentry",
        category: "Observability",
        description: "Inspect Sentry projects, error issues, and stack traces via Sentry REST API.",
        default_base_url: "https://sentry.io/api/0",
        base_url_field: Some("base_url"),
        auth: AuthScheme::Bearer,
        extra_headers: &[],
        test_path: "/organizations/",
        fields: F_TENANT_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "issues",
                method: "GET",
                path_template: "/projects/{org}/{project}/issues/",
                description: "List/search Sentry issues (`q` -> `query`).",
                mutates: false,
                query_param: Some("query"),
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "issue_events",
                method: "GET",
                path_template: "/issues/{issue_id}/events/latest/",
                description: "Fetch the latest event & stacktrace for Sentry `issue_id`.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "pagerduty",
        tool_prefix: "pagerduty",
        name: "PagerDuty",
        category: "Observability",
        description: "List active incidents, on-call schedules, and acknowledge alerts via PagerDuty v2.",
        default_base_url: "https://api.pagerduty.com",
        base_url_field: None,
        auth: AuthScheme::SingleHeader {
            header: "Authorization",
            key_field: "token",
        },
        extra_headers: &[("Accept", "application/vnd.pagerduty+json;version=2")],
        test_path: "/abilities",
        fields: &[(
            "token",
            "PagerDuty Token (format: Token token=xxx)",
            "Token token=u+...",
            true,
        )],
        actions: &[
            ConnectorAction {
                suffix: "incidents",
                method: "GET",
                path_template: "/incidents?limit=25",
                description: "List PagerDuty incidents.",
                mutates: false,
                query_param: Some("statuses[]"),
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "oncalls",
                method: "GET",
                path_template: "/oncalls?limit=25",
                description: "List who is currently on-call in PagerDuty.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "hashicorp-vault",
        tool_prefix: "hvault",
        name: "HashiCorp Vault",
        category: "Cloud & Infra",
        description: "Check HashiCorp Vault health and read KV secrets metadata via Vault HTTP API v1.",
        default_base_url: "https://vault.example.com:8200",
        base_url_field: Some("base_url"),
        auth: AuthScheme::SingleHeader {
            header: "X-Vault-Token",
            key_field: "token",
        },
        extra_headers: &[],
        test_path: "/v1/sys/health",
        fields: F_TENANT_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "health",
                method: "GET",
                path_template: "/v1/sys/health",
                description: "Check HashiCorp Vault seal and health status.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "read_kv",
                method: "GET",
                path_template: "/v1/{mount}/data/{path}",
                description: "Read a KV v2 entry at `mount`/`path`.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    // --- Project Management, Design & Collaboration (7) ---
    EnterprisePluginDef {
        id: "asana",
        tool_prefix: "asana",
        name: "Asana",
        category: "Project Management",
        description: "List workspaces, projects, and create tasks via Asana REST API v1.",
        default_base_url: "https://app.asana.com/api/1.0",
        base_url_field: None,
        auth: AuthScheme::Bearer,
        extra_headers: &[],
        test_path: "/users/me",
        fields: F_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "projects",
                method: "GET",
                path_template: "/projects?limit=30",
                description: "List Asana projects.",
                mutates: false,
                query_param: Some("workspace"),
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "create_task",
                method: "POST",
                path_template: "/tasks",
                description: "Create an Asana task (`body: {data: {name, projects}}`).",
                mutates: true,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "trello",
        tool_prefix: "trello",
        name: "Trello",
        category: "Project Management",
        description: "List Trello boards, cards, and create cards via Trello REST API v1.",
        default_base_url: "https://api.trello.com/1",
        base_url_field: None,
        auth: AuthScheme::QueryPair {
            q1: "key",
            k1: "api_key",
            q2: "token",
            k2: "token",
        },
        extra_headers: &[],
        test_path: "/members/me",
        fields: &[
            ("api_key", "Trello API Key", "32-char hex key", true),
            ("token", "Trello OAuth Token", "ATTA...", true),
        ],
        actions: &[
            ConnectorAction {
                suffix: "boards",
                method: "GET",
                path_template: "/members/me/boards",
                description: "List Trello boards for the authenticated user.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "create_card",
                method: "POST",
                path_template: "/cards",
                description: "Create a Trello card (`body: {idList, name, desc}`).",
                mutates: true,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "monday",
        tool_prefix: "monday",
        name: "Monday.com",
        category: "Project Management",
        description: "Query Monday.com boards and items via Monday GraphQL API v2.",
        default_base_url: "https://api.monday.com/v2",
        base_url_field: Some("base_url"),
        auth: AuthScheme::SingleHeader {
            header: "Authorization",
            key_field: "token",
        },
        extra_headers: &[("API-Version", "2024-10")],
        test_path: "",
        fields: F_TOKEN,
        actions: &[ConnectorAction {
            suffix: "graphql",
            method: "POST",
            path_template: "",
            description: "Run a Monday.com GraphQL query (`body: {query: 'query { boards(limit:10) { id name } }'}`).",
            mutates: true,
            query_param: None,
            is_graphql: true,
        }],
    },
    EnterprisePluginDef {
        id: "clickup",
        tool_prefix: "clickup",
        name: "ClickUp",
        category: "Project Management",
        description: "List ClickUp workspaces/tasks and create tasks via ClickUp REST API v2.",
        default_base_url: "https://api.clickup.com/api/v2",
        base_url_field: None,
        auth: AuthScheme::SingleHeader {
            header: "Authorization",
            key_field: "token",
        },
        extra_headers: &[],
        test_path: "/user",
        fields: F_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "teams",
                method: "GET",
                path_template: "/team",
                description: "List ClickUp workspaces/teams.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "create_task",
                method: "POST",
                path_template: "/list/{list_id}/task",
                description: "Create a ClickUp task in `list_id`.",
                mutates: true,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "airtable",
        tool_prefix: "airtable",
        name: "Airtable",
        category: "Knowledge & Docs",
        description: "List bases, query records, and insert rows via Airtable Web API v0.",
        default_base_url: "https://api.airtable.com/v0",
        base_url_field: None,
        auth: AuthScheme::Bearer,
        extra_headers: &[],
        test_path: "/meta/bases",
        fields: F_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "records",
                method: "GET",
                path_template: "/{base_id}/{table}",
                description: "List records from Airtable `base_id`/`table`.",
                mutates: false,
                query_param: Some("filterByFormula"),
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "create_records",
                method: "POST",
                path_template: "/{base_id}/{table}",
                description: "Create records in Airtable `base_id`/`table`.",
                mutates: true,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "figma",
        tool_prefix: "figma",
        name: "Figma",
        category: "Design",
        description: "Inspect Figma files, design nodes, and comments via Figma REST API v1.",
        default_base_url: "https://api.figma.com/v1",
        base_url_field: None,
        auth: AuthScheme::SingleHeader {
            header: "X-Figma-Token",
            key_field: "token",
        },
        extra_headers: &[],
        test_path: "/me",
        fields: &[("token", "Figma Personal Access Token", "figd_...", true)],
        actions: &[
            ConnectorAction {
                suffix: "get_file",
                method: "GET",
                path_template: "/files/{file_key}?depth=2",
                description: "Inspect Figma document tree for `file_key`.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "comments",
                method: "GET",
                path_template: "/files/{file_key}/comments",
                description: "Read comments on Figma `file_key`.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "zoom",
        tool_prefix: "zoom",
        name: "Zoom",
        category: "Communication",
        description: "List upcoming Zoom meetings and schedule new meetings via Zoom REST API v2.",
        default_base_url: "https://api.zoom.us/v2",
        base_url_field: None,
        auth: AuthScheme::Bearer,
        extra_headers: &[],
        test_path: "/users/me",
        fields: F_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "meetings",
                method: "GET",
                path_template: "/users/me/meetings",
                description: "List Zoom meetings for the authenticated user.",
                mutates: false,
                query_param: Some("type"),
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "create_meeting",
                method: "POST",
                path_template: "/users/me/meetings",
                description: "Schedule a Zoom meeting (`body: {topic, start_time, duration}`).",
                mutates: true,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    // --- CRM, Support & Enterprise ERP (7) ---
    EnterprisePluginDef {
        id: "salesforce",
        tool_prefix: "salesforce",
        name: "Salesforce CRM",
        category: "CRM & ERP",
        description: "Run SOQL queries and manage Salesforce SObjects via Salesforce REST API.",
        default_base_url: "https://example.my.salesforce.com",
        base_url_field: Some("base_url"),
        auth: AuthScheme::Bearer,
        extra_headers: &[],
        test_path: "/services/data/v61.0/limits",
        fields: F_TENANT_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "query",
                method: "GET",
                path_template: "/services/data/v61.0/query",
                description: "Execute a Salesforce SOQL query (`q`).",
                mutates: false,
                query_param: Some("q"),
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "create_record",
                method: "POST",
                path_template: "/services/data/v61.0/sobjects/{sobject}",
                description: "Create a Salesforce `sobject` record.",
                mutates: true,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "hubspot",
        tool_prefix: "hubspot",
        name: "HubSpot CRM",
        category: "CRM & ERP",
        description: "Search and create contacts, companies, and deals via HubSpot CRM API v3.",
        default_base_url: "https://api.hubapi.com",
        base_url_field: None,
        auth: AuthScheme::Bearer,
        extra_headers: &[],
        test_path: "/crm/v3/objects/contacts?limit=1",
        fields: &[("token", "HubSpot Private App Token", "pat-eu1-...", true)],
        actions: &[
            ConnectorAction {
                suffix: "contacts",
                method: "GET",
                path_template: "/crm/v3/objects/contacts?limit=25",
                description: "List HubSpot CRM contacts.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "deals",
                method: "GET",
                path_template: "/crm/v3/objects/deals?limit=25",
                description: "List HubSpot CRM deals.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "create_contact",
                method: "POST",
                path_template: "/crm/v3/objects/contacts",
                description: "Create a HubSpot contact (`body: {properties: {...}}`).",
                mutates: true,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "zendesk",
        tool_prefix: "zendesk",
        name: "Zendesk Support",
        category: "CRM & ERP",
        description: "Search support tickets, inspect details, and create/update tickets via Zendesk v2.",
        default_base_url: "https://example.zendesk.com",
        base_url_field: Some("base_url"),
        auth: AuthScheme::BasicPair {
            user_key: "email_token_user",
            pass_key: "token",
        },
        extra_headers: &[],
        test_path: "/api/v2/users/me.json",
        fields: &[
            (
                "base_url",
                "Zendesk Subdomain URL",
                "https://your-company.zendesk.com",
                false,
            ),
            (
                "email_token_user",
                "Agent Email + /token",
                "agent@company.com/token",
                false,
            ),
            ("token", "Zendesk API Token", "api_token...", true),
        ],
        actions: &[
            ConnectorAction {
                suffix: "search",
                method: "GET",
                path_template: "/api/v2/search.json",
                description: "Search Zendesk tickets (`q` -> `query`).",
                mutates: false,
                query_param: Some("query"),
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "create_ticket",
                method: "POST",
                path_template: "/api/v2/tickets.json",
                description: "Create a Zendesk ticket (`body: {ticket: {subject, comment}}`).",
                mutates: true,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "intercom",
        tool_prefix: "intercom",
        name: "Intercom",
        category: "CRM & ERP",
        description: "Inspect customer conversations and contacts via Intercom REST API v2.",
        default_base_url: "https://api.intercom.io",
        base_url_field: None,
        auth: AuthScheme::Bearer,
        extra_headers: &[("Intercom-Version", "2.11"), ("Accept", "application/json")],
        test_path: "/me",
        fields: F_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "conversations",
                method: "GET",
                path_template: "/conversations?per_page=20",
                description: "List recent Intercom conversations.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "contacts",
                method: "GET",
                path_template: "/contacts?per_page=20",
                description: "List Intercom contacts.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "servicenow",
        tool_prefix: "servicenow",
        name: "ServiceNow ITSM",
        category: "CRM & ERP",
        description: "Query and create IT incidents and CMDB records via ServiceNow Table API.",
        default_base_url: "https://example.service-now.com",
        base_url_field: Some("base_url"),
        auth: AuthScheme::BasicPair {
            user_key: "username",
            pass_key: "password",
        },
        extra_headers: &[("Accept", "application/json")],
        test_path: "/api/now/table/incident?sysparm_limit=1",
        fields: &[
            (
                "base_url",
                "ServiceNow Instance URL",
                "https://your-instance.service-now.com",
                false,
            ),
            ("username", "ServiceNow Username", "api.user", false),
            ("password", "Password / API Secret", "secret...", true),
        ],
        actions: &[
            ConnectorAction {
                suffix: "incidents",
                method: "GET",
                path_template: "/api/now/table/incident?sysparm_limit=20",
                description: "Query ServiceNow incidents (`q` -> `sysparm_query`).",
                mutates: false,
                query_param: Some("sysparm_query"),
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "create_incident",
                method: "POST",
                path_template: "/api/now/table/incident",
                description: "Create a ServiceNow incident.",
                mutates: true,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "sap-odata",
        tool_prefix: "sap",
        name: "SAP S/4HANA (OData)",
        category: "CRM & ERP",
        description: "Query SAP S/4HANA and Business Technology Platform OData v2/v4 services.",
        default_base_url: "https://sap.example.com",
        base_url_field: Some("base_url"),
        auth: AuthScheme::Bearer,
        extra_headers: &[("Accept", "application/json")],
        test_path: "/sap/opu/odata/sap/",
        fields: F_TENANT_TOKEN,
        actions: &[ConnectorAction {
            suffix: "query",
            method: "GET",
            path_template: "/{path}",
            description: "Query an SAP OData entity set at `path` (optional `$filter` via `q`).",
            mutates: false,
            query_param: Some("$filter"),
            is_graphql: false,
        }],
    },
    EnterprisePluginDef {
        id: "oracle-netsuite",
        tool_prefix: "netsuite",
        name: "Oracle NetSuite",
        category: "CRM & ERP",
        description: "Query NetSuite REST Record and SuiteQL endpoints with OAuth 2.0 Bearer tokens.",
        default_base_url: "https://example.suitetalk.api.netsuite.com",
        base_url_field: Some("base_url"),
        auth: AuthScheme::Bearer,
        extra_headers: &[("Prefer", "transient")],
        test_path: "/services/rest/record/v1/metadata-catalog",
        fields: F_TENANT_TOKEN,
        actions: &[ConnectorAction {
            suffix: "suiteql",
            method: "POST",
            path_template: "/services/rest/query/v1/suiteql?limit=50",
            description: "Run a NetSuite SuiteQL query (`body: {q: 'SELECT ...'}`).",
            mutates: false,
            query_param: None,
            is_graphql: false,
        }],
    },
    // --- Commerce, Payments & Communications (5) ---
    EnterprisePluginDef {
        id: "stripe",
        tool_prefix: "stripe",
        name: "Stripe",
        category: "Finance & Commerce",
        description: "Inspect Stripe balance, customers, invoices, and charges via Stripe REST API v1.",
        default_base_url: "https://api.stripe.com/v1",
        base_url_field: None,
        auth: AuthScheme::BasicApiKey { key_field: "token" },
        extra_headers: &[],
        test_path: "/balance",
        fields: &[(
            "token",
            "Stripe Secret / Restricted Key",
            "rk_live_... or sk_test_...",
            true,
        )],
        actions: &[
            ConnectorAction {
                suffix: "balance",
                method: "GET",
                path_template: "/balance",
                description: "Read current Stripe account balance.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "customers",
                method: "GET",
                path_template: "/customers?limit=20",
                description: "List Stripe customers (optional `q` -> `email` filter).",
                mutates: false,
                query_param: Some("email"),
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "invoices",
                method: "GET",
                path_template: "/invoices?limit=20",
                description: "List recent Stripe invoices.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "paypal",
        tool_prefix: "paypal",
        name: "PayPal",
        category: "Finance & Commerce",
        description: "Inspect PayPal orders, invoices, and payouts via PayPal REST API v2.",
        default_base_url: "https://api-m.paypal.com",
        base_url_field: Some("base_url"),
        auth: AuthScheme::Bearer,
        extra_headers: &[],
        test_path: "/v2/invoicing/invoices?page_size=1",
        fields: F_TENANT_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "get_order",
                method: "GET",
                path_template: "/v2/checkout/orders/{id}",
                description: "Inspect a PayPal order by `id`.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "invoices",
                method: "GET",
                path_template: "/v2/invoicing/invoices?page_size=20",
                description: "List PayPal invoices.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "shopify",
        tool_prefix: "shopify",
        name: "Shopify",
        category: "Finance & Commerce",
        description: "List products, orders, and inventory via Shopify Admin REST API.",
        default_base_url: "https://example.myshopify.com",
        base_url_field: Some("base_url"),
        auth: AuthScheme::SingleHeader {
            header: "X-Shopify-Access-Token",
            key_field: "token",
        },
        extra_headers: &[],
        test_path: "/admin/api/2024-10/shop.json",
        fields: F_TENANT_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "products",
                method: "GET",
                path_template: "/admin/api/2024-10/products.json?limit=25",
                description: "List Shopify store products.",
                mutates: false,
                query_param: Some("title"),
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "orders",
                method: "GET",
                path_template: "/admin/api/2024-10/orders.json?status=any&limit=25",
                description: "List recent Shopify orders.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "twilio",
        tool_prefix: "twilio",
        name: "Twilio",
        category: "Communication",
        description: "List messages and check Twilio account resources via Twilio REST API.",
        default_base_url: "https://api.twilio.com/2010-04-01",
        base_url_field: None,
        auth: AuthScheme::BasicPair {
            user_key: "account_sid",
            pass_key: "auth_token",
        },
        extra_headers: &[],
        test_path: "/Accounts.json?PageSize=1",
        fields: &[
            (
                "account_sid",
                "Account SID",
                "ACxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
                false,
            ),
            ("auth_token", "Auth Token", "auth_token...", true),
        ],
        actions: &[
            ConnectorAction {
                suffix: "messages",
                method: "GET",
                path_template: "/Accounts/{account_sid}/Messages.json?PageSize=20",
                description: "List recent Twilio SMS/WhatsApp messages for `account_sid`.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "send_sms",
                method: "POST",
                path_template: "/Accounts/{account_sid}/Messages.json",
                description: "Send an SMS/WhatsApp via Twilio (form-encoded `From`, `To`, `Body`).",
                mutates: true,
                query_param: None,
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "start_call",
                method: "POST",
                path_template: "/Accounts/{account_sid}/Calls.json",
                description: "Start an outbound Twilio voice call (form-encoded `From`, `To`, `Url` or `Twiml`).",
                mutates: true,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "sendgrid",
        tool_prefix: "sendgrid",
        name: "Twilio SendGrid",
        category: "Communication",
        description: "Send transactional email and inspect stats via SendGrid Web API v3.",
        default_base_url: "https://api.sendgrid.com/v3",
        base_url_field: None,
        auth: AuthScheme::Bearer,
        extra_headers: &[],
        test_path: "/user/profile",
        fields: &[("token", "SendGrid API Key", "SG.xxxx...", true)],
        actions: &[
            ConnectorAction {
                suffix: "send",
                method: "POST",
                path_template: "/mail/send",
                description: "Send an email via SendGrid v3 (`body: {personalizations, from, subject, content}`).",
                mutates: true,
                query_param: None,
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "stats",
                method: "GET",
                path_template: "/stats",
                description: "Fetch SendGrid delivery stats (`q` -> `start_date` YYYY-MM-DD).",
                mutates: false,
                query_param: Some("start_date"),
                is_graphql: false,
            },
        ],
    },
    // --- Cloud Storage & Data Platforms (4) ---
    EnterprisePluginDef {
        id: "dropbox",
        tool_prefix: "dropbox",
        name: "Dropbox",
        category: "Storage & Data",
        description: "List folders and search files via Dropbox API v2.",
        default_base_url: "https://api.dropboxapi.com/2",
        base_url_field: Some("base_url"),
        auth: AuthScheme::Bearer,
        extra_headers: &[],
        test_path: "",
        fields: F_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "list_folder",
                method: "POST",
                path_template: "/files/list_folder",
                description: "List files in a Dropbox folder (`body: {path: ''}`).",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "search",
                method: "POST",
                path_template: "/files/search_v2",
                description: "Search Dropbox files (`body: {query: '...'}`).",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "box",
        tool_prefix: "box",
        name: "Box",
        category: "Storage & Data",
        description: "Browse folders and search enterprise documents via Box Content API v2.",
        default_base_url: "https://api.box.com/2.0",
        base_url_field: None,
        auth: AuthScheme::Bearer,
        extra_headers: &[],
        test_path: "/users/me",
        fields: F_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "search",
                method: "GET",
                path_template: "/search?limit=25",
                description: "Search Box files and folders (`q` -> `query`).",
                mutates: false,
                query_param: Some("query"),
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "folder_items",
                method: "GET",
                path_template: "/folders/{folder_id}/items?limit=50",
                description: "List items in Box `folder_id` (`0` = root).",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "snowflake",
        tool_prefix: "snowflake",
        name: "Snowflake Data Cloud",
        category: "Storage & Data",
        description: "Execute SQL statements against Snowflake warehouses via Snowflake SQL REST API v2.",
        default_base_url: "https://example.snowflakecomputing.com",
        base_url_field: Some("base_url"),
        auth: AuthScheme::Bearer,
        extra_headers: &[("Accept", "application/json")],
        test_path: "/api/v2/statements",
        fields: F_TENANT_TOKEN,
        actions: &[ConnectorAction {
            suffix: "sql",
            method: "POST",
            path_template: "/api/v2/statements",
            description: "Run a Snowflake SQL statement (`body: {statement, warehouse, database, schema}`).",
            mutates: true,
            query_param: None,
            is_graphql: false,
        }],
    },
    EnterprisePluginDef {
        id: "supabase",
        tool_prefix: "supabase",
        name: "Supabase (PostgreSQL REST)",
        category: "Storage & Data",
        description: "Query and insert PostgreSQL rows via Supabase PostgREST API.",
        default_base_url: "https://example.supabase.co",
        base_url_field: Some("base_url"),
        auth: AuthScheme::DualHeader {
            h1: "apikey",
            k1: "api_key",
            h2: "Authorization",
            k2: "api_key",
            h2_bearer: true,
        },
        extra_headers: &[],
        test_path: "/rest/v1/",
        fields: &[
            (
                "base_url",
                "Supabase Project URL",
                "https://xxxx.supabase.co",
                false,
            ),
            (
                "api_key",
                "Supabase Anon / Service Key",
                "eyJhbGci...",
                true,
            ),
        ],
        actions: &[
            ConnectorAction {
                suffix: "query",
                method: "GET",
                path_template: "/rest/v1/{table}?select=*&limit=50",
                description: "Query rows from Supabase `table`.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "insert",
                method: "POST",
                path_template: "/rest/v1/{table}",
                description: "Insert JSON row(s) into Supabase `table`.",
                mutates: true,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
    EnterprisePluginDef {
        id: "home-assistant",
        tool_prefix: "ha",
        name: "Home Assistant",
        category: "Smart Home",
        description: "Inspect entity states and call services on a self-hosted Home Assistant instance.",
        default_base_url: "https://homeassistant.example.com",
        base_url_field: Some("base_url"),
        auth: AuthScheme::Bearer,
        extra_headers: &[],
        test_path: "/api/",
        fields: F_TENANT_TOKEN,
        actions: &[
            ConnectorAction {
                suffix: "states",
                method: "GET",
                path_template: "/api/states",
                description: "List all Home Assistant entity states.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "state",
                method: "GET",
                path_template: "/api/states/{entity_id}",
                description: "Read state and attributes for `entity_id`.",
                mutates: false,
                query_param: None,
                is_graphql: false,
            },
            ConnectorAction {
                suffix: "call_service",
                method: "POST",
                path_template: "/api/services/{domain}/{service}",
                description: "Call a Home Assistant service (e.g. `light/turn_on`, JSON `body`).",
                mutates: true,
                query_param: None,
                is_graphql: false,
            },
        ],
    },
];

/// Build `NativePluginSpec` entries for all enterprise connectors.
#[must_use]
pub(crate) fn enterprise_plugin_specs() -> Vec<NativePluginSpec> {
    ENTERPRISE_PLUGINS
        .iter()
        .map(|d| NativePluginSpec {
            id: d.id.to_owned(),
            name: d.name.to_owned(),
            category: d.category.to_owned(),
            description: d.description.to_owned(),
            default_enabled: false,
            auth_kind: "api_credentials".to_owned(),
            fallback_mode: None,
            fields: d
                .fields
                .iter()
                .map(|(k, l, p, s)| PluginFieldSpec {
                    key: (*k).to_owned(),
                    label: (*l).to_owned(),
                    placeholder: (*p).to_owned(),
                    secret: *s,
                })
                .collect(),
            tools: d
                .actions
                .iter()
                .map(|a| format!("{}.{}", d.tool_prefix, a.suffix))
                .collect(),
        })
        .collect()
}

/// Register tools for all enabled enterprise plugins into `registry`.
pub(crate) fn register_enterprise_plugin_tools(
    registry: &mut ToolRegistry,
    cfg: &NativePluginsConfig,
    data_dir: &Arc<PathBuf>,
) {
    for def in ENTERPRISE_PLUGINS {
        if !cfg.is_enabled(def.id) {
            continue;
        }
        for act in def.actions {
            registry.register(Arc::new(EnterpriseApiTool {
                data_dir: Arc::clone(data_dir),
                def,
                action: *act,
            }));
        }
    }
}

/// Look up an enterprise plugin definition by id.
#[must_use]
pub(crate) fn find_enterprise_plugin(id: &str) -> Option<&'static EnterprisePluginDef> {
    ENTERPRISE_PLUGINS.iter().find(|d| d.id == id)
}

/// Test connectivity for a configured enterprise plugin using its real `test_path`.
pub async fn test_enterprise_plugin(data_dir: &Path, plugin_id: &str) -> Result<serde_json::Value> {
    let def = find_enterprise_plugin(plugin_id).ok_or_else(|| {
        PrimeCortexError::NotFound(format!("unknown enterprise plugin {plugin_id}"))
    })?;
    let cfg = NativePluginsConfig::load(data_dir);
    let entry = cfg.plugins.get(plugin_id).cloned().unwrap_or_default();
    if def.test_path.is_empty() {
        // EXT-32: credentials-present is not endpoint-verified. Monday
        // (GraphQL) and Dropbox (POST-only) get a real authenticated
        // probe; anything else without a test path reports honestly
        // instead of a fake success.
        validate_auth_present(def, &entry)?;
        let probe: Option<(&str, serde_json::Value)> = match def.id {
            "monday" => Some(("", serde_json::json!({"query": "query { me { id name } }"}))),
            "dropbox" => Some(("/users/get_current_account", serde_json::json!({}))),
            _ => None,
        };
        let Some((probe_path, probe_body)) = probe else {
            return Ok(serde_json::json!({
                "ok": false,
                "verified": false,
                "credentials_present": true,
                "plugin": plugin_id,
                "note": "Credentials are present locally but this connector cannot be tested without a mutating request; the endpoint was NOT verified."
            }));
        };
        let out =
            execute_enterprise_request(def, &entry, "POST", probe_path, None, Some(&probe_body))
                .await?;
        return Ok(serde_json::json!({
            "ok": true,
            "verified": true,
            "plugin": plugin_id,
            "status": out["status"],
            "note": "Endpoint verified with an authenticated request."
        }));
    }
    let out = execute_enterprise_request(def, &entry, "GET", def.test_path, None, None).await?;
    Ok(serde_json::json!({
        "ok": true,
        "verified": true,
        "plugin": plugin_id,
        "status": out["status"],
    }))
}

fn validate_auth_present(def: &EnterprisePluginDef, entry: &NativePluginEntry) -> Result<()> {
    let get = |k: &str| {
        entry
            .settings
            .get(k)
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    if get("auth_method") == Some("oauth2") && get("token").is_some() {
        return Ok(());
    }
    match def.auth {
        AuthScheme::Bearer => {
            if get("token").is_none() {
                return Err(PrimeCortexError::Tool(format!(
                    "{} is not configured: set `token` in Plugins -> {}.",
                    def.name, def.name
                )));
            }
        }
        AuthScheme::BasicPair { pass_key, .. } => {
            if get(pass_key).is_none() {
                return Err(PrimeCortexError::Tool(format!(
                    "{} is not configured: set `{pass_key}` in Plugins -> {}.",
                    def.name, def.name
                )));
            }
        }
        AuthScheme::BasicApiKey { key_field } | AuthScheme::SingleHeader { key_field, .. } => {
            if get(key_field).is_none() {
                return Err(PrimeCortexError::Tool(format!(
                    "{} is not configured: set `{key_field}` in Plugins -> {}.",
                    def.name, def.name
                )));
            }
        }
        AuthScheme::DualHeader { k1, k2, .. } | AuthScheme::QueryPair { k1, k2, .. } => {
            if get(k1).is_none() || get(k2).is_none() {
                return Err(PrimeCortexError::Tool(format!(
                    "{} is not configured: set `{k1}` and `{k2}` in Plugins -> {}.",
                    def.name, def.name
                )));
            }
        }
    }
    Ok(())
}

fn b64_std(bytes: &[u8]) -> String {
    const TBL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(TBL[(b0 >> 2) as usize] as char);
        out.push(TBL[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TBL[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TBL[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Percent-encode a value for use inside one URL path segment or one
/// query value (EXT-12): unreserved bytes pass through, everything else
/// becomes `%XX` — so `/`, `?`, `#`, `%`, spaces and non-ASCII can never
/// leak out of their segment.
fn pct_encode_value(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Validate + encode one model-supplied path-template substitution
/// (EXT-12): separators and traversal segments are rejected outright;
/// anything else is percent-encoded so it stays inside its segment.
fn encode_path_segment(param: &str, val: &str) -> Result<String> {
    let val = val.trim();
    let invalid = val.is_empty()
        || val == "."
        || val == ".."
        || val.chars().any(|c| {
            c.is_whitespace() || c.is_control() || matches!(c, '/' | '\\' | '?' | '#' | '%')
        });
    if invalid {
        return Err(PrimeCortexError::InvalidInput(format!(
            "invalid path parameter `{param}` value {val:?}: \
             must be a single non-empty URL path segment (no `/`, `?`, `#`, `%`, whitespace, or `.`/`..`)"
        )));
    }
    Ok(pct_encode_value(val))
}

/// Validate a plugin `base_url` by parsing it (never by string
/// prefix): embedded userinfo is rejected, `https` is required,
/// and plain `http` is allowed only for the exact loopback hosts
/// `127.0.0.1` / `localhost` (so `http://localhost.evil.test` and
/// `http://127.0.0.1.evil.test` do not pass).
pub(crate) fn validate_enterprise_base_url(plugin: &str, base: &str) -> Result<reqwest::Url> {
    let url = reqwest::Url::parse(base.trim()).map_err(|e| {
        PrimeCortexError::InvalidInput(format!("{plugin}: invalid base_url {base:?}: {e}"))
    })?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(PrimeCortexError::InvalidInput(format!(
            "{plugin}: base_url must not contain userinfo (credentials belong in the auth settings)"
        )));
    }
    let host = url.host_str().unwrap_or_default();
    match url.scheme() {
        "https" if !host.is_empty() => Ok(url),
        "http" if host == "127.0.0.1" || host == "localhost" => Ok(url),
        _ => Err(PrimeCortexError::InvalidInput(format!(
            "{plugin}: base_url must use https:// (exact loopback http://127.0.0.1 or http://localhost only; got scheme {:?} host {host:?})",
            url.scheme()
        ))),
    }
}

pub(crate) async fn execute_enterprise_request(
    def: &EnterprisePluginDef,
    entry: &NativePluginEntry,
    method: &str,
    path: &str,
    query: Option<(&str, &str)>,
    body: Option<&serde_json::Value>,
) -> Result<serde_json::Value> {
    validate_auth_present(def, entry)?;
    let base_raw = def
        .base_url_field
        .and_then(|k| entry.settings.get(k))
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(def.default_base_url);
    let base_parsed = validate_enterprise_base_url(def.name, base_raw)?;
    let base = base_parsed.as_str().trim_end_matches('/');
    let clean_path = if path.is_empty() {
        String::new()
    } else if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("/{path}")
    };
    let mut url = format!("{base}{clean_path}");
    if let AuthScheme::QueryPair { q1, k1, q2, k2 } = def.auth {
        let v1 = entry.settings.get(k1).map(String::as_str).unwrap_or("");
        let v2 = entry.settings.get(k2).map(String::as_str).unwrap_or("");
        let sep = if url.contains('?') { '&' } else { '?' };
        // EXT-12: QueryPair credentials are percent-encoded, never raw.
        url.push_str(&format!(
            "{sep}{}={}&{}={}",
            pct_encode_value(q1),
            pct_encode_value(v1),
            pct_encode_value(q2),
            pct_encode_value(v2)
        ));
    }

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(25))
        .user_agent("primecortex-native-plugin/0.1")
        .build()
        .map_err(|e| PrimeCortexError::Tool(format!("{} http client: {e}", def.name)))?;

    let req_method = reqwest::Method::from_bytes(method.as_bytes())
        .map_err(|e| PrimeCortexError::InvalidInput(format!("invalid HTTP method: {e}")))?;
    let mut req = client.request(req_method, &url);

    for (hk, hv) in def.extra_headers {
        req = req.header(*hk, *hv);
    }
    let is_oauth = entry.settings.get("auth_method").map(String::as_str) == Some("oauth2");
    if is_oauth {
        let tok = entry
            .settings
            .get("token")
            .map(String::as_str)
            .unwrap_or("");
        req = req.bearer_auth(tok.trim());
    } else {
        match def.auth {
            AuthScheme::Bearer => {
                let tok = entry
                    .settings
                    .get("token")
                    .map(String::as_str)
                    .unwrap_or("");
                req = req.bearer_auth(tok.trim());
            }
            AuthScheme::BasicPair { user_key, pass_key } => {
                let u = entry
                    .settings
                    .get(user_key)
                    .map(String::as_str)
                    .unwrap_or("")
                    .trim();
                let p = entry
                    .settings
                    .get(pass_key)
                    .map(String::as_str)
                    .unwrap_or("")
                    .trim();
                let encoded = b64_std(format!("{u}:{p}").as_bytes());
                req = req.header("Authorization", format!("Basic {encoded}"));
            }
            AuthScheme::BasicApiKey { key_field } => {
                let k = entry
                    .settings
                    .get(key_field)
                    .map(String::as_str)
                    .unwrap_or("")
                    .trim();
                let encoded = b64_std(format!("{k}:").as_bytes());
                req = req.header("Authorization", format!("Basic {encoded}"));
            }
            AuthScheme::SingleHeader { header, key_field } => {
                let v = entry
                    .settings
                    .get(key_field)
                    .map(String::as_str)
                    .unwrap_or("")
                    .trim();
                req = req.header(header, v);
            }
            AuthScheme::DualHeader {
                h1,
                k1,
                h2,
                k2,
                h2_bearer,
            } => {
                let v1 = entry
                    .settings
                    .get(k1)
                    .map(String::as_str)
                    .unwrap_or("")
                    .trim();
                let v2 = entry
                    .settings
                    .get(k2)
                    .map(String::as_str)
                    .unwrap_or("")
                    .trim();
                req = req.header(h1, v1);
                if h2_bearer {
                    req = req.header(h2, format!("Bearer {v2}"));
                } else {
                    req = req.header(h2, v2);
                }
            }
            AuthScheme::QueryPair { .. } => {}
        }
    }
    if let Some((qk, qv)) = query
        && !qv.trim().is_empty()
    {
        req = req.query(&[(qk, qv.trim())]);
    }
    if let Some(b) = body {
        req = super::enterprise_plugins_form::apply_request_body(req, def.id, b);
    }

    let resp = req
        .send()
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("{} request failed: {e}", def.name)))?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    if status >= 400 {
        return Err(PrimeCortexError::Tool(format!(
            "{} API returned HTTP {status}: {}",
            def.name,
            text.chars().take(400).collect::<String>()
        )));
    }
    let parsed = serde_json::from_str::<serde_json::Value>(&text).unwrap_or_else(
        |_| serde_json::json!({ "text": text.chars().take(8000).collect::<String>() }),
    );
    Ok(serde_json::json!({
        "plugin": def.id,
        "status": status,
        "data": parsed,
    }))
}

/// Generic Pure-Rust Tool backed by an `EnterprisePluginDef` + `ConnectorAction`.
struct EnterpriseApiTool {
    data_dir: Arc<PathBuf>,
    def: &'static EnterprisePluginDef,
    action: ConnectorAction,
}

#[async_trait]
impl Tool for EnterpriseApiTool {
    fn definition(&self) -> ToolDefinition {
        let name = format!("{}.{}", self.def.tool_prefix, self.action.suffix);
        let mut props = serde_json::Map::new();
        // Extract `{placeholder}` path params dynamically.
        let mut rest = self.action.path_template;
        while let Some(open) = rest.find('{') {
            // SAFETY-UTF8: `open + 1` crosses the ASCII `{` found by `find`.
            #[allow(clippy::string_slice)]
            let body = &rest[open + 1..];
            if let Some(close) = body.find('}') {
                // SAFETY-UTF8: `close` is the byte index of `}` in `body`
                // per `find` on the same string.
                #[allow(clippy::string_slice)]
                let param = &body[..close];
                props.insert(
                    param.to_owned(),
                    serde_json::json!({ "type": "string", "description": format!("Path parameter `{param}`") }),
                );
                // SAFETY-UTF8: `close + 1` crosses the ASCII `}`.
                rest = {
                    #[allow(clippy::string_slice)]
                    {
                        &body[close + 1..]
                    }
                };
            } else {
                break;
            }
        }
        if let Some(qp) = self.action.query_param {
            props.insert(
                "q".to_owned(),
                serde_json::json!({ "type": "string", "description": format!("Query filter mapped to `{qp}`") }),
            );
        }
        if self.action.method != "GET" || self.action.is_graphql {
            props.insert(
                "body".to_owned(),
                serde_json::json!({ "type": "object", "description": "JSON request payload" }),
            );
        }
        ToolDefinition {
            name,
            description: format!("[{}] {}", self.def.name, self.action.description),
            parameters: serde_json::json!({
                "type": "object",
                "properties": props,
                "additionalProperties": true
            }),
            mutates: self.action.mutates,
            requires_approval: self.action.mutates,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        // Transparently refresh expiring OAuth 2.0 access tokens before calling the API.
        let _ = super::plugin_oauth::ensure_fresh_oauth_token(&self.data_dir, self.def.id).await;
        let cfg = NativePluginsConfig::load(&self.data_dir);
        let entry = cfg.plugins.get(self.def.id).cloned().unwrap_or_default();
        let mut path = self.action.path_template.to_owned();
        // Substitute `{param}` placeholders from arguments or plugin settings.
        while let Some(open) = path.find('{') {
            // SAFETY-UTF8: `open + 1` crosses the ASCII `{` found by `find`.
            #[allow(clippy::string_slice)]
            let body = &path[open + 1..];
            let Some(close) = body.find('}') else {
                break;
            };
            // SAFETY-UTF8: `close` is the byte index of `}` in `body`.
            #[allow(clippy::string_slice)]
            let key = body[..close].to_owned();
            let val = arguments
                .get(&key)
                .and_then(|v| v.as_str())
                .or_else(|| entry.settings.get(&key).map(String::as_str))
                .ok_or_else(|| {
                    PrimeCortexError::InvalidInput(format!(
                        "{}.{}: missing required parameter `{key}`",
                        self.def.tool_prefix, self.action.suffix
                    ))
                })?;
            // EXT-12: substituted values stay inside their path segment.
            let encoded = encode_path_segment(&key, val)?;
            // SAFETY-UTF8: `open`/`open + 1 + close` are boundaries of
            // `path` (the `{`/`}` were found by `find` on this string).
            path.replace_range(open..=(open + 1 + close), &encoded);
        }
        let query = self.action.query_param.and_then(|qp| {
            arguments
                .get("q")
                .and_then(|v| v.as_str())
                .or_else(|| arguments.get(qp).and_then(|v| v.as_str()))
                .map(|v| (qp, v))
        });
        let body = arguments.get("body");
        let res =
            execute_enterprise_request(self.def, &entry, self.action.method, &path, query, body)
                .await?;
        Ok(ToolOutput::ok(res))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtins::native_plugins::builtin_plugin_catalog;
    use std::collections::HashSet;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn catalog_ships_at_least_50_unique_native_plugins() {
        let all = builtin_plugin_catalog();
        assert!(
            all.len() >= 50,
            "expected >= 50 native plugins, got {}",
            all.len()
        );
        let mut ids = HashSet::new();
        let mut tool_names = HashSet::new();
        for spec in &all {
            assert!(
                ids.insert(spec.id.clone()),
                "duplicate plugin id {}",
                spec.id
            );
            for t in &spec.tools {
                assert!(tool_names.insert(t.clone()), "duplicate tool name {t}");
            }
        }
    }

    #[tokio::test]
    async fn enterprise_plugin_executes_real_http_request_against_loopback_fixture() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(req.contains("GET /rest/api/3/issue/ENG-7"));
            assert!(req.to_ascii_lowercase().contains("authorization: basic "));
            let body = r#"{"key":"ENG-7","fields":{"summary":"Fix switch VLAN"}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let dir = std::env::temp_dir().join(format!("pc-ent-plug-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut cfg = NativePluginsConfig::default();
        let mut entry = NativePluginEntry {
            enabled: true,
            ..Default::default()
        };
        entry
            .settings
            .insert("base_url".into(), format!("http://{addr}"));
        entry
            .settings
            .insert("email".into(), "dev@example.com".into());
        entry.settings.insert("token".into(), "secret-token".into());
        cfg.plugins.insert("atlassian-jira".into(), entry);
        cfg.save(&dir).expect("save cfg");

        let mut reg = ToolRegistry::new();
        register_enterprise_plugin_tools(&mut reg, &cfg, &Arc::new(dir.clone()));
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s1".into(),
        };
        let out = reg
            .dispatch(
                &ctx,
                &primecortex_types::ToolCall {
                    id: "c1".into(),
                    name: "jira.get_issue".into(),
                    arguments: serde_json::json!({ "id": "ENG-7" }),
                },
            )
            .await
            .expect("dispatch");
        assert!(!out.is_error, "{out:?}");
        assert_eq!(out.content["data"]["key"], "ENG-7");
        srv.await.expect("server");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enterprise_base_url_is_parsed_not_prefix_checked() {
        // Allowed: https anywhere, http exact loopback hosts (+ports/paths).
        for ok in [
            "https://api.example.com/v1",
            "https://127.0.0.1:6443",
            "http://127.0.0.1:8080",
            "http://localhost:3000/base",
            "http://localhost",
        ] {
            assert!(
                validate_enterprise_base_url("demo", ok).is_ok(),
                "must allow {ok}"
            );
        }
        // Rejected: prefix look-alikes the old string check let through.
        for bad in [
            "http://localhost.evil.test",
            "http://localhost.evil.test:8080",
            "http://127.0.0.1.evil.test",
            "http://127.0.0.10",
            "http://example.com",
            "ftp://example.com",
            "https://",
            "not a url",
        ] {
            assert!(
                validate_enterprise_base_url("demo", bad).is_err(),
                "must reject {bad}"
            );
        }
        // Userinfo rejected even on https/loopback (exact host check
        // must not be fooled by `user@host` forms either way).
        for bad in [
            "https://user:pass@example.com",
            "https://example.com@evil.test",
            "http://user@localhost:8080",
        ] {
            let err = validate_enterprise_base_url("demo", bad).expect_err("userinfo rejected");
            assert!(err.to_string().contains("userinfo"), "got: {err}");
        }
        // Every catalog default passes its own validation.
        for def in ENTERPRISE_PLUGINS {
            assert!(
                validate_enterprise_base_url(def.name, def.default_base_url).is_ok(),
                "default base_url for {} must validate",
                def.name
            );
        }
    }

    #[tokio::test]
    async fn ext12_path_params_cannot_escape_their_segment() {
        let dir = std::env::temp_dir().join(format!(
            "pc-ext12-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut cfg = NativePluginsConfig::default();
        let mut entry = NativePluginEntry {
            enabled: true,
            ..Default::default()
        };
        // Closed loopback port: without segment validation the call would
        // fail with a connection error; with it, validation fires first.
        entry
            .settings
            .insert("base_url".into(), "http://127.0.0.1:1".into());
        entry
            .settings
            .insert("email".into(), "dev@example.com".into());
        entry.settings.insert("token".into(), "secret-token".into());
        cfg.plugins.insert("atlassian-jira".into(), entry);
        cfg.save(&dir).expect("save cfg");

        let mut reg = ToolRegistry::new();
        register_enterprise_plugin_tools(&mut reg, &cfg, &Arc::new(dir.clone()));
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "ext12".into(),
        };
        let err = reg
            .dispatch(
                &ctx,
                &primecortex_types::ToolCall {
                    id: "c1".into(),
                    name: "jira.get_issue".into(),
                    arguments: serde_json::json!({ "id": "../../billing/accounts?x=1#" }),
                },
            )
            .await
            .expect_err("traversal path param must be rejected before any request");
        assert!(
            err.to_string().contains("path parameter"),
            "segment validation error expected, got: {err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ext32_empty_test_path_performs_a_real_verified_request() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"data":{"me":{"id":"42"}}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let dir = std::env::temp_dir().join(format!(
            "pc-ext32-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut cfg = NativePluginsConfig::default();
        let mut entry = NativePluginEntry {
            enabled: true,
            ..Default::default()
        };
        entry
            .settings
            .insert("base_url".into(), format!("http://{addr}"));
        entry.settings.insert("token".into(), "monday-token".into());
        cfg.plugins.insert("monday".into(), entry);
        cfg.save(&dir).expect("save cfg");

        let out = test_enterprise_plugin(&dir, "monday")
            .await
            .expect("monday probe");
        let _ = tokio::time::timeout(Duration::from_secs(2), srv).await;
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "probe must hit the endpoint"
        );
        assert_eq!(out["ok"], true, "probe result: {out}");
        assert_eq!(
            out["verified"], true,
            "result must distinguish verified from credentials-present: {out}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
