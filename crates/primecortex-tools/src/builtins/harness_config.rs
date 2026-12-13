//! Agent Harness Self-Customization (`harness.*`).
//!
//! Lets the agent (or the user via the Web UI) inspect and customize its own
//! runtime harness cleanly at runtime:
//! - `harness.get_config`: read active language, theme, custom system instructions,
//!   split-pane default tab, and enabled native plugins.
//! - `harness.set_instructions`: set or append persistent custom system-prompt
//!   instructions stored in `<data_dir>/harness.json` (injected into every turn).
//! - `harness.set_ui`: change live UI language (`en`, `de`, `fr`, `es`, `ja`, `zh`),
//!   theme (`copper-graphite`, `paper-light`, `tokyo-night`, `catppuccin-mocha`,
//!   `gruvbox-dark`, `monochrome`), or default right split-pane tab.
//! - `harness.toggle_plugin`: enable or disable any native Pure-Rust plugin.
//! - `harness.save_skill`: author or update a persistent `SKILL.md` workflow in
//!   `<data_dir>/skills/<name>/SKILL.md` so the agent learns durable procedures.

use super::native_plugins::NativePluginsConfig;
use super::path::{optional_bool, optional_string, required_string};
use crate::{Tool, ToolContext, ToolRegistry};
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Supported UI localization codes.
pub const SUPPORTED_LANGUAGES: &[&str] = &["en", "de", "fr", "es", "ja", "zh"];

/// Supported UI themes.
pub const SUPPORTED_THEMES: &[&str] = &[
    "copper-graphite",
    "paper-light",
    "tokyo-night",
    "catppuccin-mocha",
    "gruvbox-dark",
    "monochrome",
];

/// Persistent runtime harness configuration (`<data_dir>/harness.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarnessConfig {
    #[serde(default = "default_language")]
    pub language: String,
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default)]
    pub custom_instructions: String,
    #[serde(default = "default_split_tab")]
    pub default_split_tab: String,
    #[serde(default)]
    pub revision: u64,
}

fn default_language() -> String {
    "en".to_owned()
}
fn default_theme() -> String {
    "copper-graphite".to_owned()
}
fn default_split_tab() -> String {
    "newtab".to_owned()
}

impl Default for HarnessConfig {
    fn default() -> Self {
        Self {
            language: default_language(),
            theme: default_theme(),
            custom_instructions: String::new(),
            default_split_tab: default_split_tab(),
            revision: 0,
        }
    }
}

impl HarnessConfig {
    /// On-disk path inside `<data_dir>`.
    #[must_use]
    pub fn path(data_dir: &Path) -> PathBuf {
        data_dir.join("harness.json")
    }

    /// Load harness config or return defaults.
    #[must_use]
    pub fn load(data_dir: &Path) -> Self {
        std::fs::read_to_string(Self::path(data_dir))
            .ok()
            .and_then(|s| serde_json::from_str::<Self>(&s).ok())
            .unwrap_or_default()
    }

    /// Atomically persist harness config and bump revision for live UI sync.
    pub fn save(&mut self, data_dir: &Path) -> Result<()> {
        std::fs::create_dir_all(data_dir)
            .map_err(|e| PrimeCortexError::Tool(format!("harness mkdir: {e}")))?;
        self.revision = self.revision.saturating_add(1);
        let path = Self::path(data_dir);
        let tmp = data_dir.join(format!("harness.json.tmp.{}", std::process::id()));
        let body = serde_json::to_string_pretty(self)
            .map_err(|e| PrimeCortexError::Tool(format!("harness serialize: {e}")))?;
        std::fs::write(&tmp, body)
            .map_err(|e| PrimeCortexError::Tool(format!("harness write: {e}")))?;
        std::fs::rename(&tmp, &path)
            .map_err(|e| PrimeCortexError::Tool(format!("harness rename: {e}")))?;
        Ok(())
    }

    /// Format custom instructions and UI language alignment for system-prompt injection.
    #[must_use]
    pub fn prompt_block(&self) -> Option<String> {
        let mut lines = Vec::new();
        let lang = self.language.trim();
        if !lang.is_empty() && lang != "en" {
            lines.push(format!(
                "- Configured UI language: `{lang}` (default to this when the user's message is language-neutral; always follow the user's message language when explicit)."
            ));
        }
        let trimmed = self.custom_instructions.trim();
        if !trimmed.is_empty() {
            lines.push(trimmed.to_owned());
        }
        if lines.is_empty() {
            None
        } else {
            Some(format!(
                "\n\n## Custom Harness Instructions\n{}\n",
                lines.join("\n")
            ))
        }
    }
}

/// Register all `harness.*` self-customization tools into a `ToolRegistry`.
pub fn register_harness_tools(registry: &mut ToolRegistry, data_dir: &Path) {
    let dir = Arc::new(data_dir.to_path_buf());
    registry.register(Arc::new(HarnessGetConfigTool {
        data_dir: Arc::clone(&dir),
    }));
    registry.register(Arc::new(HarnessSetInstructionsTool {
        data_dir: Arc::clone(&dir),
    }));
    registry.register(Arc::new(HarnessSetUiTool {
        data_dir: Arc::clone(&dir),
    }));
    registry.register(Arc::new(HarnessTogglePluginTool {
        data_dir: Arc::clone(&dir),
    }));
    registry.register(Arc::new(HarnessSaveSkillTool {
        data_dir: Arc::clone(&dir),
    }));
}

struct HarnessGetConfigTool {
    data_dir: Arc<PathBuf>,
}

#[async_trait]
impl Tool for HarnessGetConfigTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "harness.get_config".into(),
            description: "Inspect the current PrimeCortex harness configuration (UI language, theme, custom instructions, default split-pane tab, and active native plugins).".into(),
            parameters: serde_json::json!({"type":"object","properties":{},"additionalProperties":false}),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, _ctx: &ToolContext, _arguments: serde_json::Value) -> Result<ToolOutput> {
        let cfg = HarnessConfig::load(&self.data_dir);
        let plugins = NativePluginsConfig::load(&self.data_dir);
        let active_plugins: Vec<String> = plugins
            .views()
            .into_iter()
            .filter(|p| p.enabled)
            .map(|p| p.id)
            .collect();
        Ok(ToolOutput::ok(serde_json::json!({
            "language": cfg.language,
            "supported_languages": SUPPORTED_LANGUAGES,
            "theme": cfg.theme,
            "supported_themes": SUPPORTED_THEMES,
            "default_split_tab": cfg.default_split_tab,
            "custom_instructions": cfg.custom_instructions,
            "active_plugins": active_plugins,
            "revision": cfg.revision,
        })))
    }
}

struct HarnessSetInstructionsTool {
    data_dir: Arc<PathBuf>,
}

#[async_trait]
impl Tool for HarnessSetInstructionsTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "harness.set_instructions".into(),
            description: "Update or append persistent custom system-prompt instructions for the agent harness (applied automatically on subsequent turns).".into(),
            parameters: serde_json::json!({
                "type":"object",
                "properties":{
                    "instructions":{"type":"string","description":"New instructions text (empty string clears)."},
                    "append":{"type":"boolean","description":"If true, append to existing instructions instead of replacing."}
                },
                "required":["instructions"],
                "additionalProperties":false
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let text = required_string(&arguments, "instructions")?;
        let append = optional_bool(&arguments, "append", false)?;
        let mut cfg = HarnessConfig::load(&self.data_dir);
        if append && !cfg.custom_instructions.trim().is_empty() {
            cfg.custom_instructions =
                format!("{}\n{}", cfg.custom_instructions.trim_end(), text.trim());
        } else {
            cfg.custom_instructions = text.trim().to_owned();
        }
        cfg.save(&self.data_dir)?;
        Ok(ToolOutput::ok(serde_json::json!({
            "ok": true,
            "custom_instructions": cfg.custom_instructions,
            "revision": cfg.revision,
        })))
    }
}

struct HarnessSetUiTool {
    data_dir: Arc<PathBuf>,
}

#[async_trait]
impl Tool for HarnessSetUiTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "harness.set_ui".into(),
            description: "Customize the live PrimeCortex Web UI: switch language (en/de/fr/es/ja/zh), theme (copper-graphite/paper-light/tokyo-night/catppuccin-mocha/gruvbox-dark/monochrome), or default split-pane tab (browser/terminal/canvas/files/newtab).".into(),
            parameters: serde_json::json!({
                "type":"object",
                "properties":{
                    "language":{"type":"string","enum":["en","de","fr","es","ja","zh"]},
                    "theme":{"type":"string","enum":["copper-graphite","paper-light","tokyo-night","catppuccin-mocha","gruvbox-dark","monochrome"]},
                    "default_split_tab":{"type":"string","enum":["browser","terminal","canvas","files","newtab"]}
                },
                "additionalProperties":false
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let mut cfg = HarnessConfig::load(&self.data_dir);
        if let Some(lang) = optional_string(&arguments, "language")? {
            let l = lang.trim().to_ascii_lowercase();
            if !SUPPORTED_LANGUAGES.contains(&l.as_str()) {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "unsupported language {l:?}"
                )));
            }
            cfg.language = l;
        }
        if let Some(theme) = optional_string(&arguments, "theme")? {
            let t = theme.trim().to_ascii_lowercase();
            if !SUPPORTED_THEMES.contains(&t.as_str()) {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "unsupported theme {t:?}"
                )));
            }
            cfg.theme = t;
        }
        if let Some(tab) = optional_string(&arguments, "default_split_tab")? {
            cfg.default_split_tab = tab.trim().to_ascii_lowercase();
        }
        cfg.save(&self.data_dir)?;
        Ok(ToolOutput::ok(serde_json::json!({
            "ok": true,
            "language": cfg.language,
            "theme": cfg.theme,
            "default_split_tab": cfg.default_split_tab,
            "revision": cfg.revision,
        })))
    }
}

struct HarnessTogglePluginTool {
    data_dir: Arc<PathBuf>,
}

#[async_trait]
impl Tool for HarnessTogglePluginTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "harness.toggle_plugin".into(),
            description: "Enable or disable a native Pure-Rust plugin (e.g. github, calendar, slack, notion, linear, canvas, web-search).".into(),
            parameters: serde_json::json!({
                "type":"object",
                "properties":{
                    "plugin_id":{"type":"string"},
                    "enabled":{"type":"boolean"}
                },
                "required":["plugin_id","enabled"],
                "additionalProperties":false
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let plugin_id = required_string(&arguments, "plugin_id")?;
        let enabled = optional_bool(&arguments, "enabled", true)?;
        let mut cfg = NativePluginsConfig::load(&self.data_dir);
        let entry = cfg.plugins.entry(plugin_id.clone()).or_default();
        entry.enabled = enabled;
        cfg.save(&self.data_dir)?;
        Ok(ToolOutput::ok(serde_json::json!({
            "ok": true,
            "plugin_id": plugin_id,
            "enabled": enabled,
        })))
    }
}

struct HarnessSaveSkillTool {
    data_dir: Arc<PathBuf>,
}

#[async_trait]
impl Tool for HarnessSaveSkillTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "harness.save_skill".into(),
            description: "Create or update a reusable SKILL.md procedure in the harness skills directory so the agent remembers custom workflows across sessions.".into(),
            parameters: serde_json::json!({
                "type":"object",
                "properties":{
                    "name":{"type":"string","description":"Lowercase skill slug (letters, digits, hyphens)."},
                    "description":{"type":"string","description":"One-line trigger description."},
                    "body":{"type":"string","description":"Markdown instructions for the skill."}
                },
                "required":["name","description","body"],
                "additionalProperties":false
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let raw_name = required_string(&arguments, "name")?;
        let slug: String = raw_name
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .map(|c| c.to_ascii_lowercase())
            .take(48)
            .collect();
        if slug.is_empty() {
            return Err(PrimeCortexError::InvalidInput("invalid skill name".into()));
        }
        let desc = required_string(&arguments, "description")?;
        let body = required_string(&arguments, "body")?;
        let skill_dir = self.data_dir.join("skills").join(&slug);
        std::fs::create_dir_all(&skill_dir)
            .map_err(|e| PrimeCortexError::Tool(format!("harness.save_skill mkdir: {e}")))?;
        let content = format!("---\nname: {slug}\ndescription: {desc}\n---\n\n{body}\n");
        let path = skill_dir.join("SKILL.md");
        std::fs::write(&path, content)
            .map_err(|e| PrimeCortexError::Tool(format!("harness.save_skill write: {e}")))?;
        Ok(ToolOutput::ok(serde_json::json!({
            "ok": true,
            "skill": slug,
            "path": path.to_string_lossy(),
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn harness_config_roundtrip_and_prompt_block() {
        let dir = std::env::temp_dir().join(format!("pc-harness-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = HarnessConfig::load(&dir);
        assert_eq!(cfg.language, "en");
        assert!(cfg.prompt_block().is_none());
        cfg.language = "de".into();
        cfg.theme = "tokyo-night".into();
        cfg.custom_instructions = "Always answer concisely.".into();
        cfg.save(&dir).expect("save");
        let reloaded = HarnessConfig::load(&dir);
        assert_eq!(reloaded.language, "de");
        assert_eq!(reloaded.theme, "tokyo-night");
        assert_eq!(reloaded.revision, 1);
        assert!(
            reloaded
                .prompt_block()
                .expect("prompt block")
                .contains("Always answer concisely.")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
