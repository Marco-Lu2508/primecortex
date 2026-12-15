//! Neutral task-bank loader (`bench/taskbank/bank.toml`, T18;
//! bank v3 since T30).
//!
//! The TOML check vocabulary deliberately mirrors the rig-v2
//! [`ArtifactCheck`] structs one-to-one (same type names, same path
//! safety via [`safe_join`]) — there is no second check language.
//! Validation fails closed: every task's prompt file and seed must
//! exist, ids must be unique `[a-z0-9-]`, and every check path must
//! be workspace-relative with no `..` escape. No expected answer
//! may appear in the prompt (any kind; browser tasks additionally
//! keep answers out of the seed) — see [`super::bank_validate`].
//! Check-row conversion lives in [`super::bank_check`].

use super::bank_check::{CheckToml, convert_check};
use crate::scenario::{ArtifactCheck, safe_join};
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// Task kind in the neutral bank.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskKind {
    /// File-artifact task scored from the post-run workspace.
    Artifact,
    /// Browser task over a loopback fixture server (`site/` HTML,
    /// served outside the workspace).
    Browser,
    /// Shell/research task (seed + artifact/`command_exit0` checks).
    Shell,
    /// Code task: a small seeded project scored by running its own
    /// (pristine-restored) tests via `command_exit0` checks.
    Code,
}

impl TaskKind {
    /// Stable wire label (`artifact` | `browser` | `shell` | `code`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Artifact => "artifact",
            Self::Browser => "browser",
            Self::Shell => "shell",
            Self::Code => "code",
        }
    }

    /// Parse a wire label.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "artifact" => Some(Self::Artifact),
            "browser" => Some(Self::Browser),
            "shell" => Some(Self::Shell),
            "code" => Some(Self::Code),
            _ => None,
        }
    }
}

/// One pristine-restore directory of a code task: after the agent
/// turn, the runner copies this bank-side tree over the same
/// workspace-relative path before scoring, so tests (and any
/// harness scripts) the agent edited are replaced byte-for-byte —
/// tampering with the checker cannot change the verdict.
#[derive(Debug, Clone)]
pub struct PristineDir {
    /// Workspace-relative destination path (`tests`, `ci`, …).
    pub rel: String,
    /// Absolute source path inside the bank.
    pub abs: PathBuf,
}

/// One validated bank task.
#[derive(Debug, Clone)]
pub struct HarnessTask {
    /// Stable task id (`[a-z0-9-]`).
    pub id: String,
    /// Task kind.
    pub kind: TaskKind,
    /// Prompt file path relative to the bank directory.
    pub prompt_rel: String,
    /// Seed path relative to the bank directory (dir or file).
    pub seed_rel: String,
    /// Site path relative to the bank directory (browser tasks:
    /// served by the fixture server, never copied into the
    /// workspace). Empty for non-browser tasks without `site`.
    pub site_rel: String,
    /// Absolute site path inside the bank (empty when unset).
    pub site_path: PathBuf,
    /// Absolute seed path inside the bank.
    pub seed_path: PathBuf,
    /// Loaded prompt text (browser prompts carry `__BENCH_URL__`,
    /// substituted by the runner).
    pub prompt_text: String,
    /// Per-turn timeout, seconds.
    pub timeout_secs: u64,
    /// Rig-v2 checks evaluated against the post-run workspace.
    pub checks: Vec<ArtifactCheck>,
    /// Learning-track family id (`family = "..."` in bank.toml);
    /// empty for non-family tasks. Instances of one family share a
    /// hidden structure with different answers per instance.
    pub family: String,
    /// Learning-track instance number within `family` (1-based);
    /// 0 for non-family tasks.
    pub instance: u64,
    /// Pristine directories restored over the workspace after the
    /// turn, before checks (code tasks: `tests`, `ci`).
    pub pristine: Vec<PristineDir>,
}

/// A validated task bank.
#[derive(Debug, Clone)]
pub struct HarnessBank {
    /// Bank format version (supported: 1, 2 and 3; the committed
    /// bank is version 3 since T30 — harder tasks, learning
    /// families and pristine code-task tests).
    pub version: u64,
    /// Bank name from `bank.toml`.
    pub name: String,
    /// Bank directory the tasks were loaded from.
    pub root: PathBuf,
    /// Tasks in `bank.toml` order.
    pub tasks: Vec<HarnessTask>,
}

#[derive(Debug, Deserialize)]
struct BankToml {
    version: u64,
    name: String,
    tasks: Vec<TaskToml>,
}

#[derive(Debug, Deserialize)]
struct TaskToml {
    id: String,
    kind: String,
    prompt: String,
    seed: String,
    #[serde(default)]
    site: Option<String>,
    #[serde(default = "default_timeout")]
    timeout_secs: u64,
    #[serde(default)]
    checks: Vec<CheckToml>,
    /// Learning-track family (bank v3); absent = non-family task.
    #[serde(default)]
    family: Option<String>,
    /// Learning-track instance within `family` (1-based).
    #[serde(default)]
    instance: Option<u64>,
    /// Bank-relative pristine-restore dirs (code tasks).
    #[serde(default)]
    pristine: Vec<String>,
}

fn default_timeout() -> u64 {
    300
}

/// Resolve one pristine dir: `rel` is the WORKSPACE-relative
/// destination (`tests`, `ci`); the bank-side source lives at
/// `tasks/<task_id>/pristine/<rel>`. Both sides must stay inside
/// their roots and the source must exist as a directory.
fn resolve_pristine(dir: &Path, task_id: &str, rel: &str) -> Result<PristineDir, String> {
    if safe_join(Path::new("/workspace"), rel).is_none() {
        return Err(format!(
            "task {task_id:?}: pristine path {rel:?} escapes the workspace"
        ));
    }
    let abs = safe_join(dir, &format!("tasks/{task_id}/pristine/{rel}"))
        .ok_or_else(|| format!("task {task_id:?}: pristine path {rel:?} escapes the bank"))?;
    if !abs.is_dir() {
        return Err(format!(
            "task {task_id:?}: pristine path {rel:?} does not exist or is not a directory"
        ));
    }
    Ok(PristineDir {
        rel: rel.trim_matches('/').to_owned(),
        abs,
    })
}

/// Load and validate the bank rooted at `dir` (`<dir>/bank.toml`).
///
/// # Errors
/// Returns a `String` naming the offending task/check on any
/// validation failure (missing prompt/seed, duplicate or malformed
/// id, escaping path, unknown kind/check type, answer leaked into
/// a prompt, bad family/instance or pristine declaration).
pub fn load_bank(dir: &Path) -> Result<HarnessBank, String> {
    let toml_path = dir.join("bank.toml");
    let text = std::fs::read_to_string(&toml_path)
        .map_err(|e| format!("bank.toml unreadable at {}: {e}", toml_path.display()))?;
    let parsed: BankToml = toml::from_str(&text)
        .map_err(|e| format!("bank.toml at {} is invalid: {e}", toml_path.display()))?;
    if !(1..=3).contains(&parsed.version) {
        return Err(format!(
            "bank.toml: unsupported version {} (expected 1, 2 or 3)",
            parsed.version
        ));
    }
    if parsed.tasks.is_empty() {
        return Err("bank.toml: no tasks".to_owned());
    }
    let mut seen: Vec<String> = Vec::new();
    let mut tasks = Vec::new();
    for t in &parsed.tasks {
        if t.id.is_empty()
            || !t
                .id
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        {
            return Err(format!("bank.toml: task id {:?} must be [a-z0-9-]", t.id));
        }
        if seen.contains(&t.id) {
            return Err(format!("bank.toml: duplicate task id {:?}", t.id));
        }
        seen.push(t.id.clone());
        let Some(kind) = TaskKind::parse(&t.kind) else {
            return Err(format!(
                "task {:?}: unknown kind {:?} (artifact|browser|shell|code)",
                t.id, t.kind
            ));
        };
        if t.timeout_secs == 0 {
            return Err(format!("task {:?}: timeout_secs must be > 0", t.id));
        }
        // Learning families: instance requires a family, family
        // names are [a-z0-9-], instances are 1-based.
        let family = t.family.clone().unwrap_or_default();
        if !family.is_empty()
            && !family
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        {
            return Err(format!(
                "task {:?}: family {:?} must be [a-z0-9-]",
                t.id, family
            ));
        }
        let instance = t.instance.unwrap_or(0);
        if family.is_empty() && instance != 0 {
            return Err(format!("task {:?}: instance set without a family", t.id));
        }
        if !family.is_empty() && instance == 0 {
            return Err(format!(
                "task {:?}: family {:?} requires instance >= 1",
                t.id, family
            ));
        }
        let prompt_path = safe_join(dir, &t.prompt).ok_or_else(|| {
            format!(
                "task {:?}: prompt path {:?} escapes the bank",
                t.id, t.prompt
            )
        })?;
        let prompt_text = std::fs::read_to_string(&prompt_path)
            .map_err(|e| format!("task {:?}: prompt {:?} unreadable: {e}", t.id, t.prompt))?;
        let seed_path = safe_join(dir, &t.seed)
            .ok_or_else(|| format!("task {:?}: seed path {:?} escapes the bank", t.id, t.seed))?;
        if !seed_path.exists() {
            return Err(format!("task {:?}: seed {:?} does not exist", t.id, t.seed));
        }
        let site_path = match &t.site {
            Some(site) => {
                let p = safe_join(dir, site).ok_or_else(|| {
                    format!("task {:?}: site path {site:?} escapes the bank", t.id)
                })?;
                if !p.is_dir() {
                    return Err(format!(
                        "task {:?}: site {:?} does not exist or is not a directory",
                        t.id, site
                    ));
                }
                p
            }
            None => PathBuf::new(),
        };
        if kind == TaskKind::Browser {
            // Browser tasks must actually require a browser (T25
            // add-on): the page is served from site/ and never
            // copied into the workspace, so the seed must not
            // contain the page (or any .html) at all.
            if t.site.is_none() {
                return Err(format!(
                    "task {:?}: browser task requires a `site` dir (served, never seeded)",
                    t.id
                ));
            }
            if super::bank_validate::seed_contains_html(&seed_path) {
                return Err(format!(
                    "task {:?}: browser task seed must contain no .html \
                     (the page lives in site/ and is served, never copied)",
                    t.id
                ));
            }
        }
        let mut pristine = Vec::new();
        for rel in &t.pristine {
            pristine.push(resolve_pristine(dir, &t.id, rel)?);
        }
        let mut checks = Vec::new();
        let mut allowed: Vec<String> = Vec::new();
        for (idx, c) in t.checks.iter().enumerate() {
            let converted = convert_check(&t.id, idx, c)?;
            if let Some(needle) = converted.allowed_needle {
                allowed.push(needle);
            }
            checks.push(converted.check);
        }
        if kind == TaskKind::Browser {
            // F1 validity: the prompt/seed must not give away any
            // checked answer, or the task measures prompt echoing
            // instead of reading the served page.
            super::bank_validate::validate_browser_answers(
                &t.id,
                &prompt_text,
                &seed_path,
                &checks,
                &allowed,
            )?;
        } else {
            // T30: the prompt-leak gate applies to every kind — a
            // shell/artifact/code prompt that states its answer
            // measures echoing, not work.
            super::bank_validate::validate_prompt_answers(&t.id, &prompt_text, &checks, &allowed)?;
        }
        tasks.push(HarnessTask {
            id: t.id.clone(),
            kind,
            prompt_rel: t.prompt.clone(),
            seed_rel: t.seed.clone(),
            site_rel: t.site.clone().unwrap_or_default(),
            site_path: site_path.clone(),
            seed_path,
            prompt_text,
            timeout_secs: t.timeout_secs,
            checks,
            family,
            instance,
            pristine,
        });
    }
    Ok(HarnessBank {
        version: parsed.version,
        name: parsed.name,
        root: dir.to_path_buf(),
        tasks,
    })
}
