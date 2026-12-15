//! Strict fail-closed read-only guard for the background research loop.
//!
//! A tool is allowed only when it neither mutates nor requires
//! approval (checked first, regardless of name) and its name does
//! not match the blocked prefix/verb lists. This is the mechanical
//! fence of Phase A: no rule elsewhere may weaken it.

use primecortex_tools::ToolRegistry;
use primecortex_types::ToolDefinition;
use std::sync::Arc;

/// Whether `def` may run inside the background proactive research loop.
#[must_use]
pub fn is_proactive_read_only_tool(def: &ToolDefinition) -> bool {
    if def.mutates || def.requires_approval {
        return false;
    }
    let name = def.name.trim().to_ascii_lowercase();
    const BLOCKED_PREFIXES: &[&str] = &[
        "browser.",
        "computer.",
        "shell.",
        "code.",
        "programmatic",
        "video.",
        "image.generate",
        "image.edit",
        "music.",
        "voice.speak",
        "live.",
    ];
    if BLOCKED_PREFIXES.iter().any(|p| name.starts_with(p)) {
        return false;
    }
    const BLOCKED_VERBS: &[&str] = &[
        ".write", ".edit", ".delete", ".remove", ".create", ".update", ".send", ".post", ".push",
        ".publish", ".share", ".exec", ".run", ".kill", ".open", ".close", ".commit", ".merge",
        ".trigger", ".deploy", ".forget", ".add",
    ];
    !BLOCKED_VERBS.iter().any(|v| name.ends_with(v))
}

/// Filter `base` into a strictly read-only [`ToolRegistry`] safe for background proactive runs.
#[must_use]
pub fn build_proactive_readonly_registry(base: &ToolRegistry) -> ToolRegistry {
    let mut out = ToolRegistry::new();
    for def in base.all_catalog_definitions() {
        if is_proactive_read_only_tool(&def)
            && let Some(tool) = base.get(&def.name)
        {
            out.register(Arc::clone(&tool));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_tools::builtin_registry;
    use std::collections::HashSet;

    #[test]
    fn proactive_read_only_guard_blocks_all_mutating_shell_browser_and_send_tools() {
        let full = builtin_registry();
        let ro = build_proactive_readonly_registry(&full);
        let defs = ro.all_catalog_definitions();
        let ro_names: HashSet<String> = defs.iter().map(|d| d.name.clone()).collect();

        assert!(ro_names.contains("fs.read"));
        assert!(ro_names.contains("fs.ls"));
        assert!(ro_names.contains("fs.grep"));
        assert!(ro_names.contains("git.status"));

        for forbidden in [
            "fs.write",
            "fs.edit",
            "shell.run",
            "shell.open",
            "browser.cua",
            "browser.open",
            "browser.fetch",
            "video.generate",
            "image.generate",
            "music.generate",
            "voice.speak",
        ] {
            assert!(
                !ro_names.contains(forbidden),
                "proactive read-only guard must block {forbidden}"
            );
        }

        // Zero approval-gated or mutating tools survive the fence.
        for def in &defs {
            assert!(
                !def.mutates && !def.requires_approval,
                "Phase-A registry must contain no mutating/approval tool, found {}",
                def.name
            );
        }

        // Synthetic external send tool blocked even when marked innocuous.
        let send_def = ToolDefinition {
            name: "slack.send".into(),
            description: "Send Slack message".into(),
            parameters: serde_json::json!({}),
            requires_approval: false,
            mutates: false,
        };
        assert!(!is_proactive_read_only_tool(&send_def));

        // Innocuous-looking name but mutating/approval flags still blocked.
        for (mutates, requires_approval) in [(true, false), (false, true), (true, true)] {
            let def = ToolDefinition {
                name: "notes.peek".into(),
                description: "Peek".into(),
                parameters: serde_json::json!({}),
                requires_approval,
                mutates,
            };
            assert!(!is_proactive_read_only_tool(&def));
        }
    }
}
