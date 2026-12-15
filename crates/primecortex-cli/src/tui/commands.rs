//! User slash-command templates and `/permissions` formatting
//! (T17 items 6 and 1(c)).
//!
//! Templates are markdown files: `<data-dir>/commands/<name>.md` is
//! always loaded; `<cwd>/.primecortex/commands/<name>.md` only when
//! the workspace is trusted ([`primecortex_core::trust`]) — a cloned
//! repo must not be able to plant prompts the user triggers by
//! accident. The file stem is the command name and must match
//! `[a-z0-9-]`; the body is the prompt template. Substitution:
//! `$ARGUMENTS` = the whole argument string, `$1`..`$9` = the
//! whitespace-split arguments (missing ones expand to empty).
//! Shell injection (`` !`cmd` ``) is intentionally NOT executed in
//! v1 — such text stays literal; the TUI state machine gains no new
//! exec surface.
//!
//! [`permission_lines`] renders loaded [`SourcedRule`]s (via
//! [`PolicyRuleSet::sourced_rules`]) for the read-only `/permissions`
//! listing. It never writes rules.

use primecortex_core::{PolicyRuleSet, RuleAction, RuleSource, SourcedRule};
use std::collections::BTreeMap;
use std::path::Path;

/// One user slash-command template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserCommand {
    /// Command name (file stem, `[a-z0-9-]`).
    pub name: String,
    /// Template body (trimmed file contents).
    pub body: String,
}

/// Whether `name` is a valid template command name (`[a-z0-9-]`,
/// non-empty).
#[must_use]
pub fn valid_command_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Expand `$ARGUMENTS` and `$1`..`$9` in `body` against `arg`.
/// Missing positional arguments expand to the empty string; any
/// other `$` stays literal.
#[must_use]
pub fn expand_template(body: &str, arg: &str) -> String {
    let parts: Vec<&str> = arg.split_whitespace().collect();
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        let mut probe = chars.clone();
        let mut matched = true;
        for expect in "ARGUMENTS".chars() {
            if probe.next() != Some(expect) {
                matched = false;
                break;
            }
        }
        if matched {
            out.push_str(arg);
            chars = probe;
            continue;
        }
        match chars.peek() {
            Some(d @ '1'..='9') => {
                let idx = (*d as usize) - ('1' as usize);
                chars.next();
                if let Some(part) = parts.get(idx) {
                    out.push_str(part);
                }
            }
            _ => out.push('$'),
        }
    }
    out
}

fn load_dir(dir: &Path, into: &mut BTreeMap<String, String>) {
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = read.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if !valid_command_name(stem) {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(&path) {
            into.insert(stem.to_owned(), text.trim().to_owned());
        }
    }
}

/// Load user templates: data-dir commands always, workspace
/// commands only for a trusted workspace. Workspace entries win
/// over data-dir entries of the same name. Unreadable directories
/// and files are skipped (best effort, like skill loading).
#[must_use]
pub fn load_user_commands(data_dir: Option<&Path>, cwd: Option<&Path>) -> Vec<UserCommand> {
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    if let Some(data) = data_dir {
        load_dir(&data.join("commands"), &mut map);
    }
    if let (Some(data), Some(ws)) = (data_dir, cwd)
        && primecortex_core::is_trusted_workspace(data, ws)
    {
        load_dir(&ws.join(".primecortex").join("commands"), &mut map);
    }
    map.into_iter()
        .map(|(name, body)| UserCommand { name, body })
        .collect()
}

/// One display line per rule: source, tool, pattern, action.
#[must_use]
pub fn permission_lines(rules: &[SourcedRule]) -> Vec<String> {
    rules
        .iter()
        .map(|sourced| {
            let source = match sourced.source {
                RuleSource::DataDir => "data-dir",
                RuleSource::Workspace => "workspace",
            };
            let action = match sourced.rule.action {
                RuleAction::Allow => "allow",
                RuleAction::Ask => "ask",
                RuleAction::Deny => "deny",
            };
            let pattern = sourced.rule.pattern.as_deref().unwrap_or("*");
            let override_flag = if sourced.rule.override_approval {
                " (override_approval)"
            } else {
                ""
            };
            format!(
                "[{source}] {} pattern={pattern} -> {action}{override_flag}",
                sourced.rule.tool
            )
        })
        .collect()
}

/// [`permission_lines`] over a loaded set's provenance view.
#[must_use]
pub fn permission_lines_from_set(set: &PolicyRuleSet) -> Vec<String> {
    permission_lines(&set.sourced_rules())
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_core::PolicyRule;

    fn temp(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pc-t17b-commands-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn expansion_table() {
        assert_eq!(expand_template("fix $ARGUMENTS", "a b  c"), "fix a b  c");
        assert_eq!(
            expand_template("$1 then $2", "alpha beta"),
            "alpha then beta"
        );
        assert_eq!(expand_template("[$9]", "only"), "[]", "missing arg → empty");
        assert_eq!(expand_template("$1$1", "x"), "xx");
        assert_eq!(
            expand_template("cost $5 and $x and $$", "a b c d e"),
            "cost e and $x and $$"
        );
        assert_eq!(expand_template("no subs", ""), "no subs");
        assert_eq!(expand_template("$ARGUMENTS", ""), "");
        assert_eq!(expand_template("$0 stays", "a"), "$0 stays");
    }

    #[test]
    fn valid_names_only_lowercase_digits_dash() {
        assert!(valid_command_name("review-pr"));
        assert!(valid_command_name("a1"));
        assert!(!valid_command_name(""));
        assert!(!valid_command_name("Review"));
        assert!(!valid_command_name("my_cmd"));
        assert!(!valid_command_name("../evil"));
    }

    #[test]
    fn loader_data_always_workspace_only_when_trusted() {
        let data = temp("data");
        let ws = temp("ws");
        std::fs::create_dir_all(data.join("commands")).expect("data commands");
        std::fs::write(data.join("commands/review.md"), "data review $1").expect("w");
        std::fs::write(data.join("commands/Bad_Name.md"), "skip me").expect("w");
        std::fs::write(data.join("commands/notes.txt"), "skip me too").expect("w");
        let ws_cmds = ws.join(".primecortex/commands");
        std::fs::create_dir_all(&ws_cmds).expect("ws commands");
        std::fs::write(ws_cmds.join("review.md"), "ws review $ARGUMENTS").expect("w");
        std::fs::write(ws_cmds.join("local-only.md"), "local").expect("w");

        // Untrusted: workspace templates are ignored entirely.
        let untrusted = load_user_commands(Some(&data), Some(&ws));
        assert_eq!(
            untrusted,
            vec![UserCommand {
                name: "review".to_owned(),
                body: "data review $1".to_owned()
            }],
            "untrusted workspace must contribute nothing"
        );

        // Trusted: workspace loads and wins the same-name slot.
        primecortex_core::trust_workspace(&data, &ws).expect("trust");
        let trusted = load_user_commands(Some(&data), Some(&ws));
        assert_eq!(
            trusted,
            vec![
                UserCommand {
                    name: "local-only".to_owned(),
                    body: "local".to_owned()
                },
                UserCommand {
                    name: "review".to_owned(),
                    body: "ws review $ARGUMENTS".to_owned()
                },
            ]
        );
        let _ = std::fs::remove_dir_all(&data);
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn permission_lines_carry_source_and_action() {
        let rules = vec![
            SourcedRule {
                rule: PolicyRule::new("shell.run", RuleAction::Allow),
                source: RuleSource::DataDir,
            },
            SourcedRule {
                rule: PolicyRule {
                    pattern: Some("src/**".to_owned()),
                    override_approval: true,
                    ..PolicyRule::new("fs.write", RuleAction::Deny)
                },
                source: RuleSource::Workspace,
            },
        ];
        assert_eq!(
            permission_lines(&rules),
            vec![
                "[data-dir] shell.run pattern=* -> allow".to_owned(),
                "[workspace] fs.write pattern=src/** -> deny (override_approval)".to_owned(),
            ]
        );
        assert!(permission_lines(&[]).is_empty());
    }
}
