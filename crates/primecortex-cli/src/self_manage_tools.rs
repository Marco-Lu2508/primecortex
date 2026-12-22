//! Self-management built-in tools: `skill.manage`, `mcp.manage`, and `settings.manage`.
//! Mounted alongside `schedule.manage` in `cli/agent_build.rs` so the agent can
//! manage its own skills, MCP servers, and non-secret settings across CLI, Web,
//! Desktop, and messaging gateways — mirroring Hermes' self-management tools.

use async_trait::async_trait;
use primecortex_tools::{Tool, ToolContext};
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

fn valid_slug(raw: &str) -> Result<String> {
    let s = raw.trim();
    if s.is_empty()
        || s.len() > 64
        || !s
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(PrimeCortexError::InvalidInput(format!(
            "invalid name `{s}` (use 1..=64 chars of A-Z, a-z, 0-9, '-', '_')"
        )));
    }
    Ok(s.to_owned())
}

fn require_str<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| PrimeCortexError::InvalidInput(format!("missing required field `{key}`")))
}

fn valid_subfile_rel(raw: &str) -> Result<(String, String)> {
    let s = raw.trim().replace('\\', "/");
    let parts: Vec<&str> = s.split('/').collect();
    if parts.len() != 2 {
        return Err(PrimeCortexError::InvalidInput(format!(
            "supporting file `{raw}` must be exactly one level deep (<dir>/<file>)"
        )));
    }
    let (dir, file) = (parts[0], parts[1]);
    if !primecortex_skills::SKILL_SUBFILE_DIRS.contains(&dir) {
        return Err(PrimeCortexError::InvalidInput(format!(
            "supporting file dir `{dir}` must be one of {:?}",
            primecortex_skills::SKILL_SUBFILE_DIRS
        )));
    }
    if file.is_empty()
        || file.len() > 80
        || file.contains("..")
        || !file
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
        || file.starts_with('.')
    {
        return Err(PrimeCortexError::InvalidInput(format!(
            "invalid supporting filename `{file}`"
        )));
    }
    Ok((dir.to_owned(), file.to_owned()))
}

/// `skill.manage` — create, update, list, view, or delete `<data-dir>/skills/<name>/SKILL.md`
/// and one-level-deep supporting files (`references/`, `scripts/`, `templates/`).
pub struct SkillManageTool {
    skills_dir: PathBuf,
}

impl SkillManageTool {
    #[must_use]
    pub fn new(skills_dir: PathBuf) -> Self {
        Self { skills_dir }
    }
}

#[async_trait]
impl Tool for SkillManageTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "skill.manage".to_owned(),
            description: "Manage persistent agent skills (agentskills.io format). \
                Actions: list, view, save, delete, write_file, remove_file. \
                Authoring rules: (1) extract from real tasks/corrections, never generic fluff; \
                (2) description must state clearly WHEN to load it (trigger); \
                (3) keep SKILL.md under 500 lines and offload detail 1 level deep into references/, scripts/, or templates/; \
                (4) match freedom to fragility (text guideline vs template vs strict script); \
                (5) give one clear default + one working example; \
                (6) revise from real execution traces. `save` validates YAML and rejects leaked secrets."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "view", "save", "delete", "write_file", "remove_file"] },
                    "name": { "type": "string", "description": "Skill slug (A-Za-z0-9_-)." },
                    "content": { "type": "string", "description": "Full SKILL.md markdown (for save) or file text (for write_file)." },
                    "file_path": { "type": "string", "description": "One-level relative path for write_file/remove_file (e.g. references/api.md)." }
                },
                "required": ["action"]
            }),
            mutates: true,
            requires_approval: false,
        }
    }

    async fn run(&self, _ctx: &ToolContext, args: Value) -> Result<ToolOutput> {
        let action = require_str(&args, "action")?;
        match action {
            "list" => {
                let mut names = Vec::new();
                if let Ok(rd) = std::fs::read_dir(&self.skills_dir) {
                    for entry in rd.flatten() {
                        let p = entry.path();
                        if p.is_dir() && p.join("SKILL.md").is_file() {
                            if let Some(n) = p.file_name().and_then(|s| s.to_str()) {
                                names.push(n.to_owned());
                            }
                        } else if p.extension().and_then(|e| e.to_str()) == Some("md")
                            && let Some(n) = p.file_stem().and_then(|s| s.to_str())
                        {
                            names.push(n.to_owned());
                        }
                    }
                }
                names.sort();
                Ok(ToolOutput::ok(
                    json!({ "skills": names, "dir": self.skills_dir }),
                ))
            }
            "view" => {
                let slug = valid_slug(require_str(&args, "name")?)?;
                let dir_md = self.skills_dir.join(&slug).join("SKILL.md");
                let flat_md = self.skills_dir.join(format!("{slug}.md"));
                let path = if dir_md.is_file() { dir_md } else { flat_md };
                let text = std::fs::read_to_string(&path).map_err(|e| {
                    PrimeCortexError::Tool(format!("read skill `{slug}` failed: {e}"))
                })?;
                Ok(ToolOutput::ok(json!({ "name": slug, "content": text })))
            }
            "save" => {
                let slug = valid_slug(require_str(&args, "name")?)?;
                let content = args.get("content").and_then(Value::as_str).ok_or_else(|| {
                    PrimeCortexError::InvalidInput("save requires `content`".into())
                })?;
                let doc = primecortex_skills::parse_skill_md(content).map_err(|e| {
                    PrimeCortexError::InvalidInput(format!("invalid SKILL.md for `{slug}`: {e}"))
                })?;
                if let Some(hit) = primecortex_skills::scan_skill_for_secrets(content) {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "refusing to save skill `{slug}`: secret pattern detected ({hit})"
                    )));
                }
                let lines = content.lines().count();
                let warning = (lines > 500).then(|| {
                    format!(
                        "SKILL.md is {lines} lines (>500 recommended); move detail into references/, scripts/, or templates/ via write_file."
                    )
                });
                let dir = self.skills_dir.join(&slug);
                std::fs::create_dir_all(&dir).map_err(|e| {
                    PrimeCortexError::Tool(format!("create skill dir `{slug}` failed: {e}"))
                })?;
                let path = dir.join("SKILL.md");
                std::fs::write(&path, content).map_err(|e| {
                    PrimeCortexError::Tool(format!("write skill `{slug}` failed: {e}"))
                })?;
                Ok(ToolOutput::ok(json!({
                    "saved": slug,
                    "parsed_name": doc.name,
                    "lines": lines,
                    "bytes": content.len(),
                    "warning": warning,
                    "path": path
                })))
            }
            "write_file" => {
                let slug = valid_slug(require_str(&args, "name")?)?;
                let rel = require_str(&args, "file_path")?;
                let (sub, file) = valid_subfile_rel(rel)?;
                let content = args.get("content").and_then(Value::as_str).ok_or_else(|| {
                    PrimeCortexError::InvalidInput("write_file requires `content`".into())
                })?;
                if let Some(hit) = primecortex_skills::scan_skill_for_secrets(content) {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "refusing to write supporting file `{rel}`: secret pattern detected ({hit})"
                    )));
                }
                let dir = self.skills_dir.join(&slug).join(&sub);
                std::fs::create_dir_all(&dir).map_err(|e| {
                    PrimeCortexError::Tool(format!("create skill subdir failed: {e}"))
                })?;
                let path = dir.join(&file);
                std::fs::write(&path, content).map_err(|e| {
                    PrimeCortexError::Tool(format!("write supporting file failed: {e}"))
                })?;
                Ok(ToolOutput::ok(json!({
                    "skill": slug,
                    "file_path": format!("{sub}/{file}"),
                    "bytes": content.len()
                })))
            }
            "remove_file" => {
                let slug = valid_slug(require_str(&args, "name")?)?;
                let rel = require_str(&args, "file_path")?;
                let (sub, file) = valid_subfile_rel(rel)?;
                let path = self.skills_dir.join(&slug).join(&sub).join(&file);
                let removed = if path.is_file() {
                    std::fs::remove_file(&path).map_err(|e| {
                        PrimeCortexError::Tool(format!("remove supporting file failed: {e}"))
                    })?;
                    true
                } else {
                    false
                };
                Ok(ToolOutput::ok(json!({
                    "skill": slug,
                    "file_path": format!("{sub}/{file}"),
                    "removed": removed
                })))
            }
            "delete" => {
                let slug = valid_slug(require_str(&args, "name")?)?;
                let dir = self.skills_dir.join(&slug);
                let flat = self.skills_dir.join(format!("{slug}.md"));
                let mut removed = false;
                if dir.is_dir() {
                    std::fs::remove_dir_all(&dir).map_err(|e| {
                        PrimeCortexError::Tool(format!("delete skill `{slug}` failed: {e}"))
                    })?;
                    removed = true;
                } else if flat.is_file() {
                    std::fs::remove_file(&flat).map_err(|e| {
                        PrimeCortexError::Tool(format!("delete skill `{slug}` failed: {e}"))
                    })?;
                    removed = true;
                }
                Ok(ToolOutput::ok(
                    json!({ "deleted": slug, "removed": removed }),
                ))
            }
            other => Err(PrimeCortexError::InvalidInput(format!(
                "skill.manage unknown action `{other}`"
            ))),
        }
    }
}

/// `mcp.manage` — list, add, or remove MCP servers in `<data-dir>/mcp.toml`.
pub struct McpManageTool {
    data_dir: PathBuf,
}

impl McpManageTool {
    #[must_use]
    pub fn new(data_dir: PathBuf) -> Self {
        Self { data_dir }
    }
}

#[async_trait]
impl Tool for McpManageTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "mcp.manage".to_owned(),
            description: "Manage configured MCP servers in mcp.toml \
                (actions: list, add, remove). Returns masked auth previews only."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "add", "remove"] },
                    "name": { "type": "string", "description": "Server slug (for add/remove)." },
                    "target": { "type": "string", "description": "HTTPS URL or stdio command (for add)." },
                    "args": { "type": "array", "items": { "type": "string" } },
                    "auth_header": { "type": "string", "description": "Optional auth header value or ${ENV_VAR}." },
                    "deferred": { "type": "boolean", "description": "Load tools lazily on demand." }
                },
                "required": ["action"]
            }),
            mutates: true,
            requires_approval: true,
        }
    }

    async fn run(&self, _ctx: &ToolContext, args: Value) -> Result<ToolOutput> {
        let action = require_str(&args, "action")?;
        match action {
            "list" => {
                let items = primecortex_cli::integrations::list_mcp_summaries(&self.data_dir)
                    .map_err(|e| PrimeCortexError::Tool(format!("list MCP failed: {e}")))?;
                Ok(ToolOutput::ok(json!({ "servers": items })))
            }
            "add" => {
                let name = valid_slug(require_str(&args, "name")?)?;
                let target = require_str(&args, "target")?;
                let extra_args: Vec<String> = args
                    .get("args")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(ToOwned::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let auth_header = args
                    .get("auth_header")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                let deferred = args
                    .get("deferred")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                primecortex_cli::integrations::add_custom_mcp(
                    &self.data_dir,
                    &name,
                    target,
                    extra_args,
                    auth_header,
                    deferred,
                )
                .map_err(|e| PrimeCortexError::Tool(format!("add MCP `{name}` failed: {e}")))?;
                Ok(ToolOutput::ok(
                    json!({ "added": name, "deferred": deferred, "restart_note": "Reload or start a new turn to expose new MCP tools." }),
                ))
            }
            "remove" => {
                let name = valid_slug(require_str(&args, "name")?)?;
                let removed =
                    primecortex_cli::integrations::remove_mcp_server(&self.data_dir, &name)
                        .map_err(|e| {
                            PrimeCortexError::Tool(format!("remove MCP `{name}` failed: {e}"))
                        })?;
                Ok(ToolOutput::ok(json!({ "name": name, "removed": removed })))
            }
            other => Err(PrimeCortexError::InvalidInput(format!(
                "mcp.manage unknown action `{other}`"
            ))),
        }
    }
}

/// `settings.manage` — read or update non-secret preferences in `<data-dir>/providers.json`.
/// Never returns API keys or tokens.
pub struct SettingsManageTool {
    data_dir: PathBuf,
}

impl SettingsManageTool {
    #[must_use]
    pub fn new(data_dir: PathBuf) -> Self {
        Self { data_dir }
    }

    fn path(&self) -> PathBuf {
        self.data_dir.join("providers.json")
    }
}

fn read_providers_json(path: &Path) -> Value {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

#[async_trait]
impl Tool for SettingsManageTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "settings.manage".to_owned(),
            description: "Read or update non-secret PrimeCortex settings in providers.json \
                (actions: get, set_model, set_effort, set_provider). Never exposes API keys."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["get", "set_model", "set_effort", "set_provider"] },
                    "value": { "type": "string", "description": "New value for set_* actions." }
                },
                "required": ["action"]
            }),
            mutates: true,
            requires_approval: true,
        }
    }

    async fn run(&self, _ctx: &ToolContext, args: Value) -> Result<ToolOutput> {
        let action = require_str(&args, "action")?;
        let path = self.path();
        let mut doc = read_providers_json(&path);
        match action {
            "get" => {
                let provider_names: Vec<String> = doc
                    .get("providers")
                    .and_then(Value::as_object)
                    .map(|m| m.keys().cloned().collect())
                    .unwrap_or_default();
                Ok(ToolOutput::ok(json!({
                    "active_provider": doc.get("active_provider"),
                    "active_model": doc.get("active_model"),
                    "reasoning_effort": doc.get("reasoning_effort"),
                    "configured_providers": provider_names,
                })))
            }
            "set_model" | "set_effort" | "set_provider" => {
                let val = require_str(&args, "value")?;
                let field = match action {
                    "set_model" => "active_model",
                    "set_effort" => {
                        let allowed = ["none", "low", "medium", "high", "xhigh", "max"];
                        if !allowed.contains(&val.to_ascii_lowercase().as_str()) {
                            return Err(PrimeCortexError::InvalidInput(format!(
                                "invalid effort `{val}` (expected one of {allowed:?})"
                            )));
                        }
                        "reasoning_effort"
                    }
                    _ => "active_provider",
                };
                if let Some(obj) = doc.as_object_mut() {
                    obj.insert(field.to_owned(), Value::String(val.to_owned()));
                }
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| {
                        PrimeCortexError::Tool(format!("create data dir failed: {e}"))
                    })?;
                }
                let raw = serde_json::to_string_pretty(&doc).map_err(|e| {
                    PrimeCortexError::Tool(format!("serialize providers.json failed: {e}"))
                })?;
                std::fs::write(&path, raw).map_err(|e| {
                    PrimeCortexError::Tool(format!("write providers.json failed: {e}"))
                })?;
                Ok(ToolOutput::ok(json!({ "updated": field, "value": val })))
            }
            other => Err(PrimeCortexError::InvalidInput(format!(
                "settings.manage unknown action `{other}`"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("pc-self-manage-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).expect("mkdir");
        p
    }

    fn test_ctx() -> ToolContext {
        ToolContext {
            cwd: ".".to_owned(),
            session_id: "self-manage-test".to_owned(),
        }
    }

    #[tokio::test]
    async fn skill_manage_roundtrip_and_traversal_guard() {
        let dir = temp_dir("skills");
        let tool = SkillManageTool::new(dir.clone());
        let ctx = test_ctx();
        assert!(
            tool.run(
                &ctx,
                json!({ "action": "save", "name": "../evil", "content": "x" })
            )
            .await
            .is_err()
        );
        let valid_md =
            "---\nname: demo-skill\ndescription: Use when testing skill.manage.\n---\n# Demo\n";
        assert!(
            tool.run(
                &ctx,
                json!({ "action": "save", "name": "bad-yaml", "content": "# Missing frontmatter\n" })
            )
            .await
            .is_err()
        );
        assert!(
            tool.run(
                &ctx,
                json!({ "action": "save", "name": "leak", "content": "---\nname: leak\ndescription: d\n---\nkey=ghp_123456789012345678901234567890123456\n" })
            )
            .await
            .is_err()
        );
        tool.run(
            &ctx,
            json!({ "action": "save", "name": "demo-skill", "content": valid_md }),
        )
        .await
        .expect("save");
        tool.run(
            &ctx,
            json!({ "action": "write_file", "name": "demo-skill", "file_path": "references/api.md", "content": "details\n" }),
        )
        .await
        .expect("write_file");
        assert!(
            tool.run(
                &ctx,
                json!({ "action": "write_file", "name": "demo-skill", "file_path": "references/a/b.md", "content": "x" })
            )
            .await
            .is_err()
        );
        tool.run(
            &ctx,
            json!({ "action": "remove_file", "name": "demo-skill", "file_path": "references/api.md" }),
        )
        .await
        .expect("remove_file");
        let listed = tool
            .run(&ctx, json!({ "action": "list" }))
            .await
            .expect("list");
        assert!(listed.content.to_string().contains("demo-skill"));
        let viewed = tool
            .run(&ctx, json!({ "action": "view", "name": "demo-skill" }))
            .await
            .expect("view");
        assert!(viewed.content.to_string().contains("# Demo"));
        tool.run(&ctx, json!({ "action": "delete", "name": "demo-skill" }))
            .await
            .expect("delete");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn settings_manage_hides_secrets_and_validates_effort() {
        let dir = temp_dir("settings");
        std::fs::write(
            dir.join("providers.json"),
            r#"{"active_provider":"google-vertex","providers":{"openai":{"api_key":"sk-secret-123"}}}"#,
        )
        .expect("seed");
        let tool = SettingsManageTool::new(dir.clone());
        let ctx = test_ctx();
        let got = tool
            .run(&ctx, json!({ "action": "get" }))
            .await
            .expect("get");
        let s = got.content.to_string();
        assert!(s.contains("google-vertex"));
        assert!(!s.contains("sk-secret-123"));
        assert!(
            tool.run(&ctx, json!({ "action": "set_effort", "value": "bogus" }))
                .await
                .is_err()
        );
        tool.run(&ctx, json!({ "action": "set_effort", "value": "max" }))
            .await
            .expect("set max");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
