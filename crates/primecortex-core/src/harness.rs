//! Continual harness state (Prime Agent `H = (ρ, G, K, M)`, arXiv:2608.23552 style).
//!
//! A [`HarnessState`] manages the four mutable harness components in the
//! data dir through a CRUD surface:
//! - `ρ` prompt notes — operator/agent-editable prompt fragments
//!   (`harness/prompts/<slug>.md`). The **base system prompt is
//!   immutable**: it is stored once at init (`harness/base-prompt.md`)
//!   and no API path writes it (see [`HarnessState::update`]: the
//!   `base_prompt` component kind is refused on every mutation).
//! - `M` memory — lightweight key→text entries (`harness/memory.json`).
//!   The deep hybrid recall store (`primecortex-memory`) stays the
//!   retrieval engine; this is the harness-managed, audited surface.
//! - `K` skills — `SKILL.md` documents in the **single unified skill
//!   store** `<data>/skills/<name>/SKILL.md` (the same directory the
//!   turn-time [`primecortex_skills::SkillRegistry`] loads and the
//!   `skills` CLI commands read/write). Legacy files under the old
//!   `harness/skills/` store are migrated into the unified store on
//!   [`HarnessState::open`] (conflicts stay behind and are reported via
//!   [`SkillStoreReport`], never silently dropped). Raw harness skill
//!   writes can never create an Active skill: text claiming
//!   `status: active` is sanitized to Candidate on the way in (and on
//!   rollback restore) — promotion stays behind the eval gate in
//!   `primecortex-skills`.
//! - `G` subagent specs — named child goals (`harness/subagents.json`):
//!   label + goal prompt (+ optional timeout), consumed by waves.
//!
//! Every mutation goes through [`HarnessState::apply`]-style helpers
//! ([`create`](HarnessState::create) / [`update`](HarnessState::update) /
//! [`delete`](HarnessState::delete)) that:
//! - require a `trigger` (who/what asked: `"cli"`, `"refine:plan"`, …),
//! - append an [`AuditEntry`] (`load`ed/saved at `harness/audit.jsonl`)
//!   recording id, kind, op, key, trigger, outcome and timestamp, and
//! - snapshot the prior value into the entry, so
//!   [`rollback`](HarnessState::rollback) by audit **id** restores the
//!   exact previous state.
//!
//! Honest limits: audit/rollback history is bounded by the audit file
//! size the operator keeps (no pruning implemented yet); concurrent
//! writers are serialized by the caller (single-process assumption —
//! the daemon/CLI are the writers); rollback restores data, it does
//! not un-run agent turns that already consumed a mutated component.

use primecortex_types::{PrimeCortexError, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Directory (inside the data dir) holding all harness state.
pub const HARNESS_DIR: &str = "harness";
/// Immutable base-prompt file name (written once at init, never mutated).
pub const BASE_PROMPT_FILE: &str = "base-prompt.md";
/// Default base system prompt text (the immutable ρ₀).
pub const DEFAULT_BASE_PROMPT: &str = "You are PrimeCortex, a fast Rust agent that learns. Use \
    tools when they help; verify with real output. Answer in the language of the user's latest \
    message unless the user or a profile fact explicitly asks for another language.";
/// Audit log file name (JSONL, append-only).
pub const AUDIT_FILE: &str = "audit.jsonl";
/// Memory entries file name.
pub const MEMORY_FILE: &str = "memory.json";
/// Subdirectory (inside the data dir) of the single unified skill
/// store — the same `<data>/skills` the turn registry loads. The
/// harness K component points here; there is no second skill store.
pub const SKILL_STORE_DIR: &str = "skills";
/// Legacy skill-store subdirectory (inside `harness/`), migrated into
/// [`SKILL_STORE_DIR`] on open.
pub const LEGACY_SKILL_STORE_DIR: &str = "skills";

/// Outcome of the legacy → unified skill-store migration performed by
/// [`HarnessState::open`]. Always queryable via
/// [`HarnessState::skill_store_report`] so the CLI (`harness show`)
/// can surface it — legacy loss must never be silent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillStoreReport {
    /// Unified store directory (`<data>/skills`).
    pub unified_dir: PathBuf,
    /// Legacy store directory (`<data>/harness/skills`).
    pub legacy_dir: PathBuf,
    /// Skill names copied into the unified store on this open.
    pub migrated: Vec<String>,
    /// Skill names that already existed in the unified store (legacy
    /// copy left in place, ignored for loading — reported, not lost
    /// silently; the legacy files remain on disk for the operator).
    pub legacy_conflicts: Vec<String>,
}
/// Subagent specs file name.
pub const SUBAGENTS_FILE: &str = "subagents.json";

/// Which harness component a CRUD operation targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComponentKind {
    /// ρ — editable prompt notes (files under `harness/prompts/`).
    PromptNotes,
    /// M — memory entries (key → text).
    Memory,
    /// K — skills (`SKILL.md` documents).
    Skills,
    /// G — subagent specs (label → goal).
    Subagents,
    /// ρ₀ — the immutable base prompt. **No mutation path accepts this.**
    BasePrompt,
}

impl ComponentKind {
    /// Stable lowercase tag for audit/CLI output.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            ComponentKind::PromptNotes => "prompt_notes",
            ComponentKind::Memory => "memory",
            ComponentKind::Skills => "skills",
            ComponentKind::Subagents => "subagents",
            ComponentKind::BasePrompt => "base_prompt",
        }
    }

    /// Parse a CLI/config tag (`prompt_notes|memory|skills|subagents|base_prompt`).
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "prompt_notes" | "prompts" | "prompt" => Some(ComponentKind::PromptNotes),
            "memory" => Some(ComponentKind::Memory),
            "skills" | "skill" => Some(ComponentKind::Skills),
            "subagents" | "subagent" | "g" => Some(ComponentKind::Subagents),
            "base_prompt" | "base" => Some(ComponentKind::BasePrompt),
            _ => None,
        }
    }
}

/// One CRUD operation kind in the audit log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CrudOp {
    /// New entry created.
    Create,
    /// Existing entry replaced.
    Update,
    /// Entry removed.
    Delete,
    /// Rollback restored a prior state.
    Rollback,
    /// A held-out gate rejected an edit: audited **without** applying
    /// the edit (no transient mutation, no rollback dance).
    Reject,
}

impl CrudOp {
    /// Stable lowercase tag.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            CrudOp::Create => "create",
            CrudOp::Update => "update",
            CrudOp::Delete => "delete",
            CrudOp::Rollback => "rollback",
            CrudOp::Reject => "reject",
        }
    }
}

/// One audited mutation. `before`/`after` are the serialized component
/// values (JSON text or raw file text); `before: None` on create,
/// `after: None` on delete.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AuditEntry {
    /// Unique id (`audit-<seq>`), the rollback handle.
    pub id: String,
    /// Monotonic sequence number (per harness dir, from the log length).
    pub seq: u64,
    /// Component touched.
    pub kind: ComponentKind,
    /// Operation performed.
    pub op: CrudOp,
    /// Entry key (slug/label/name) inside the component.
    pub key: String,
    /// Who/what triggered the mutation (`"cli"`, `"refine:plan"`, …).
    pub trigger: String,
    /// Outcome text (e.g. `"created"`, `"rolled back from audit-3"`).
    pub outcome: String,
    /// Value before the mutation (`None` = did not exist).
    pub before: Option<String>,
    /// Value after the mutation (`None` = removed).
    pub after: Option<String>,
    /// Unix seconds.
    pub timestamp: i64,
}

/// One subagent spec (component G): a named child goal for waves.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SubagentSpec {
    /// Stable label (the spec key).
    pub label: String,
    /// Goal prompt handed to the child.
    pub goal: String,
    /// Optional per-child timeout in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u64>,
}

/// Harness state rooted at `<data_dir>/harness/`.
///
/// Construct with [`HarnessState::open`] (creates the layout + writes
/// the immutable base prompt on first init).
#[derive(Debug, Clone)]
pub struct HarnessState {
    root: PathBuf,
    /// Data dir (`root`'s parent) — skills live in the unified
    /// `<data>/skills` store, not under `harness/`.
    data_dir: PathBuf,
    /// Legacy-store migration performed by this `open` (reported to
    /// the operator via `harness show`, never silent).
    skill_store_report: SkillStoreReport,
}

impl HarnessState {
    /// Open (and lazily initialize) the harness under `data_dir`.
    ///
    /// First init writes `base-prompt.md` with
    /// [`DEFAULT_BASE_PROMPT`] **once**; later opens never overwrite it
    /// (the file is the immutable ρ₀ — see module docs).
    pub fn open(data_dir: impl AsRef<Path>) -> Result<Self> {
        let data_dir = data_dir.as_ref().to_path_buf();
        let root = data_dir.join(HARNESS_DIR);
        std::fs::create_dir_all(root.join("prompts"))
            .map_err(|e| PrimeCortexError::Tool(format!("harness: create prompts dir: {e}")))?;
        // Single unified skill store: `<data>/skills` (the directory
        // the turn registry loads). The legacy `harness/skills`
        // directory is migrated into it below instead of being created.
        let unified_skills = data_dir.join(SKILL_STORE_DIR);
        std::fs::create_dir_all(&unified_skills)
            .map_err(|e| PrimeCortexError::Tool(format!("harness: create skills dir: {e}")))?;
        let base = root.join(BASE_PROMPT_FILE);
        if !base.exists() {
            std::fs::write(&base, DEFAULT_BASE_PROMPT)
                .map_err(|e| PrimeCortexError::Tool(format!("harness: write base prompt: {e}")))?;
        }
        let legacy_dir = root.join(LEGACY_SKILL_STORE_DIR);
        let mut report = SkillStoreReport {
            unified_dir: unified_skills.clone(),
            legacy_dir: legacy_dir.clone(),
            migrated: Vec::new(),
            legacy_conflicts: Vec::new(),
        };
        migrate_legacy_skills(&legacy_dir, &unified_skills, &mut report);
        Ok(Self {
            root,
            data_dir,
            skill_store_report: report,
        })
    }

    /// Migration report of the `open` that built this state (legacy
    /// `harness/skills` → unified `<data>/skills`).
    #[must_use]
    pub fn skill_store_report(&self) -> &SkillStoreReport {
        &self.skill_store_report
    }

    /// The unified skill-store directory (`<data>/skills`) — the same
    /// directory the turn-time skill registry loads from.
    #[must_use]
    pub fn skill_store_dir(&self) -> PathBuf {
        self.data_dir.join(SKILL_STORE_DIR)
    }

    /// Harness root directory.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The immutable base prompt (ρ₀), read from disk.
    pub fn base_prompt(&self) -> Result<String> {
        std::fs::read_to_string(self.root.join(BASE_PROMPT_FILE))
            .map_err(|e| PrimeCortexError::Tool(format!("harness: read base prompt: {e}")))
    }

    fn audit_path(&self) -> PathBuf {
        self.root.join(AUDIT_FILE)
    }

    fn memory_path(&self) -> PathBuf {
        self.root.join(MEMORY_FILE)
    }

    fn subagents_path(&self) -> PathBuf {
        self.root.join(SUBAGENTS_FILE)
    }

    fn prompt_path(&self, slug: &str) -> PathBuf {
        self.root.join("prompts").join(format!("{slug}.md"))
    }

    fn skill_dir(&self, name: &str) -> PathBuf {
        self.skill_store_dir().join(name)
    }

    fn skill_path(&self, name: &str) -> PathBuf {
        self.skill_dir(name).join("SKILL.md")
    }

    /// All audit entries in seq order (empty when no log yet).
    pub fn audit_log(&self) -> Result<Vec<AuditEntry>> {
        let path = self.audit_path();
        if !path.exists() {
            return Ok(Vec::new());
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|e| PrimeCortexError::Tool(format!("harness: read audit log: {e}")))?;
        let mut out = Vec::new();
        for (i, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let entry: AuditEntry = serde_json::from_str(line).map_err(|e| {
                PrimeCortexError::Tool(format!("harness: corrupt audit line {}: {e}", i + 1))
            })?;
            out.push(entry);
        }
        out.sort_by_key(|e| e.seq);
        Ok(out)
    }

    fn append_audit(&self, entry: &AuditEntry) -> Result<()> {
        use std::io::Write as _;
        let line = serde_json::to_string(entry)
            .map_err(|e| PrimeCortexError::Tool(format!("harness: serialize audit: {e}")))?;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.audit_path())
            .map_err(|e| PrimeCortexError::Tool(format!("harness: open audit log: {e}")))?;
        writeln!(file, "{line}")
            .map_err(|e| PrimeCortexError::Tool(format!("harness: write audit log: {e}")))?;
        Ok(())
    }

    fn next_seq(&self) -> Result<u64> {
        Ok(self.audit_log()?.len() as u64)
    }

    /// Shared mutation core: read `before`, run `apply`, audit with the
    /// trigger, return the new audit entry. `BasePrompt` is refused
    /// here for every op — there is no API path that mutates ρ₀.
    fn mutate<T: FnOnce(&str) -> Result<Option<String>>>(
        &self,
        kind: ComponentKind,
        op: CrudOp,
        key: &str,
        trigger: &str,
        read_before: &dyn Fn() -> Result<Option<String>>,
        write_after: T,
    ) -> Result<AuditEntry> {
        if kind == ComponentKind::BasePrompt {
            return Err(PrimeCortexError::PermissionDenied(format!(
                "harness: the base prompt (ρ₀) is immutable — no CRUD path writes it (tried {op:?} on {key:?})"
            )));
        }
        if trigger.trim().is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "harness: every mutation needs a non-empty trigger".to_owned(),
            ));
        }
        let before = read_before()?;
        let after = write_after(before.as_deref().unwrap_or(""))?;
        let seq = self.next_seq()?;
        let entry = AuditEntry {
            id: format!("audit-{seq}"),
            seq,
            kind,
            op,
            key: key.to_owned(),
            trigger: trigger.to_owned(),
            outcome: match op {
                CrudOp::Create => "created".to_owned(),
                CrudOp::Update => "updated".to_owned(),
                CrudOp::Delete => "deleted".to_owned(),
                CrudOp::Rollback => "rolled back".to_owned(),
                CrudOp::Reject => "rejected".to_owned(),
            },
            before,
            after: after.clone(),
            timestamp: chrono::Utc::now().timestamp(),
        };
        self.append_audit(&entry)?;
        let _ = entry.outcome.clone();
        Ok(entry)
    }

    // -- ρ prompt notes ---------------------------------------------------

    /// Create a prompt note (fails when the slug already exists).
    pub fn create_prompt_note(&self, slug: &str, text: &str, trigger: &str) -> Result<AuditEntry> {
        validate_key(slug, "prompt note slug")?;
        self.mutate(
            ComponentKind::PromptNotes,
            CrudOp::Create,
            slug,
            trigger,
            &|| self.read_prompt_note(slug),
            |before| {
                if !before.is_empty() && self.prompt_path(slug).exists() {
                    // distinguish exists vs empty file
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "harness: prompt note {slug:?} already exists (use update)"
                    )));
                }
                if self.prompt_path(slug).exists() {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "harness: prompt note {slug:?} already exists (use update)"
                    )));
                }
                write_file(&self.prompt_path(slug), text)?;
                Ok(Some(text.to_owned()))
            },
        )
    }

    /// Read a prompt note (`None` when absent).
    pub fn read_prompt_note(&self, slug: &str) -> Result<Option<String>> {
        validate_key(slug, "prompt note slug")?;
        let path = self.prompt_path(slug);
        if !path.exists() {
            return Ok(None);
        }
        Ok(Some(std::fs::read_to_string(&path).map_err(|e| {
            PrimeCortexError::Tool(format!("harness: read prompt note: {e}"))
        })?))
    }

    /// List prompt-note slugs (sorted).
    pub fn list_prompt_notes(&self) -> Result<Vec<String>> {
        let dir = self.root.join("prompts");
        let mut out = Vec::new();
        let entries = std::fs::read_dir(&dir)
            .map_err(|e| PrimeCortexError::Tool(format!("harness: list prompts: {e}")))?;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(slug) = name.strip_suffix(".md") {
                out.push(slug.to_owned());
            }
        }
        out.sort();
        Ok(out)
    }

    /// Update a prompt note (fails when absent).
    pub fn update_prompt_note(&self, slug: &str, text: &str, trigger: &str) -> Result<AuditEntry> {
        validate_key(slug, "prompt note slug")?;
        self.mutate(
            ComponentKind::PromptNotes,
            CrudOp::Update,
            slug,
            trigger,
            &|| self.read_prompt_note(slug),
            |_before| {
                if !self.prompt_path(slug).exists() {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "harness: prompt note {slug:?} does not exist (use create)"
                    )));
                }
                write_file(&self.prompt_path(slug), text)?;
                Ok(Some(text.to_owned()))
            },
        )
    }

    /// Delete a prompt note (fails when absent).
    pub fn delete_prompt_note(&self, slug: &str, trigger: &str) -> Result<AuditEntry> {
        validate_key(slug, "prompt note slug")?;
        self.mutate(
            ComponentKind::PromptNotes,
            CrudOp::Delete,
            slug,
            trigger,
            &|| self.read_prompt_note(slug),
            |_before| {
                let path = self.prompt_path(slug);
                if !path.exists() {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "harness: prompt note {slug:?} does not exist"
                    )));
                }
                std::fs::remove_file(&path)
                    .map_err(|e| PrimeCortexError::Tool(format!("harness: delete note: {e}")))?;
                Ok(None)
            },
        )
    }

    // -- M memory -----------------------------------------------------------

    fn load_memory(&self) -> Result<BTreeMap<String, String>> {
        let path = self.memory_path();
        if !path.exists() {
            return Ok(BTreeMap::new());
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|e| PrimeCortexError::Tool(format!("harness: read memory: {e}")))?;
        if text.trim().is_empty() {
            return Ok(BTreeMap::new());
        }
        serde_json::from_str(&text)
            .map_err(|e| PrimeCortexError::Tool(format!("harness: corrupt memory file: {e}")))
    }

    fn save_memory(&self, map: &BTreeMap<String, String>) -> Result<()> {
        let text = serde_json::to_string_pretty(map)
            .map_err(|e| PrimeCortexError::Tool(format!("harness: serialize memory: {e}")))?;
        write_file(&self.memory_path(), &text)
    }

    /// Read one memory entry.
    pub fn read_memory(&self, key: &str) -> Result<Option<String>> {
        Ok(self.load_memory()?.remove(key))
    }

    /// All memory entries.
    pub fn list_memory(&self) -> Result<BTreeMap<String, String>> {
        self.load_memory()
    }

    /// Create a memory entry (fails when the key exists).
    pub fn create_memory(&self, key: &str, value: &str, trigger: &str) -> Result<AuditEntry> {
        validate_key(key, "memory key")?;
        self.mutate(
            ComponentKind::Memory,
            CrudOp::Create,
            key,
            trigger,
            &|| self.read_memory(key),
            |_before| {
                let mut map = self.load_memory()?;
                if map.contains_key(key) {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "harness: memory key {key:?} already exists (use update)"
                    )));
                }
                map.insert(key.to_owned(), value.to_owned());
                self.save_memory(&map)?;
                Ok(Some(value.to_owned()))
            },
        )
    }

    /// Update a memory entry (fails when absent).
    pub fn update_memory(&self, key: &str, value: &str, trigger: &str) -> Result<AuditEntry> {
        validate_key(key, "memory key")?;
        self.mutate(
            ComponentKind::Memory,
            CrudOp::Update,
            key,
            trigger,
            &|| self.read_memory(key),
            |_before| {
                let mut map = self.load_memory()?;
                if !map.contains_key(key) {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "harness: memory key {key:?} does not exist (use create)"
                    )));
                }
                map.insert(key.to_owned(), value.to_owned());
                self.save_memory(&map)?;
                Ok(Some(value.to_owned()))
            },
        )
    }

    /// Delete a memory entry (fails when absent).
    pub fn delete_memory(&self, key: &str, trigger: &str) -> Result<AuditEntry> {
        validate_key(key, "memory key")?;
        self.mutate(
            ComponentKind::Memory,
            CrudOp::Delete,
            key,
            trigger,
            &|| self.read_memory(key),
            |_before| {
                let mut map = self.load_memory()?;
                if map.remove(key).is_none() {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "harness: memory key {key:?} does not exist"
                    )));
                }
                self.save_memory(&map)?;
                Ok(None)
            },
        )
    }

    // -- K skills -----------------------------------------------------------

    /// Read a skill document (`None` when absent). Raw text is returned;
    /// parse with `primecortex_skills::parse_skill_md`.
    pub fn read_skill(&self, name: &str) -> Result<Option<String>> {
        validate_key(name, "skill name")?;
        let path = self.skill_path(name);
        if !path.exists() {
            return Ok(None);
        }
        Ok(Some(std::fs::read_to_string(&path).map_err(|e| {
            PrimeCortexError::Tool(format!("harness: read skill: {e}"))
        })?))
    }

    /// List skill names in the unified store (sorted).
    pub fn list_skills(&self) -> Result<Vec<String>> {
        let dir = self.skill_store_dir();
        let mut out = Vec::new();
        if !dir.exists() {
            return Ok(out);
        }
        let entries = std::fs::read_dir(&dir)
            .map_err(|e| PrimeCortexError::Tool(format!("harness: list skills: {e}")))?;
        for entry in entries.flatten() {
            if entry.path().join("SKILL.md").exists() {
                out.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
        out.sort();
        Ok(out)
    }

    /// Create a skill from raw `SKILL.md` text (fails when present).
    /// Raw text can never activate a skill: a parseable document
    /// claiming `status: active` is sanitized to Candidate (promotion
    /// score stripped) before it lands in the unified store — the
    /// same gate the turn registry enforces at load.
    pub fn create_skill(&self, name: &str, text: &str, trigger: &str) -> Result<AuditEntry> {
        validate_key(name, "skill name")?;
        let text = sanitize_raw_skill_text(text);
        let stored = text.clone();
        self.mutate(
            ComponentKind::Skills,
            CrudOp::Create,
            name,
            trigger,
            &|| self.read_skill(name),
            |_before| {
                if self.skill_path(name).exists() {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "harness: skill {name:?} already exists (use update)"
                    )));
                }
                write_file(&self.skill_path(name), &stored)?;
                Ok(Some(stored))
            },
        )
    }

    /// Update a skill (fails when absent). Same raw-write rule as
    /// [`Self::create_skill`]: never produces an Active skill.
    pub fn update_skill(&self, name: &str, text: &str, trigger: &str) -> Result<AuditEntry> {
        validate_key(name, "skill name")?;
        let text = sanitize_raw_skill_text(text);
        let stored = text.clone();
        self.mutate(
            ComponentKind::Skills,
            CrudOp::Update,
            name,
            trigger,
            &|| self.read_skill(name),
            |_before| {
                if !self.skill_path(name).exists() {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "harness: skill {name:?} does not exist (use create)"
                    )));
                }
                write_file(&self.skill_path(name), &stored)?;
                Ok(Some(stored))
            },
        )
    }

    /// Delete a skill (fails when absent).
    pub fn delete_skill(&self, name: &str, trigger: &str) -> Result<AuditEntry> {
        validate_key(name, "skill name")?;
        self.mutate(
            ComponentKind::Skills,
            CrudOp::Delete,
            name,
            trigger,
            &|| self.read_skill(name),
            |_before| {
                let dir = self.skill_dir(name);
                if !self.skill_path(name).exists() {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "harness: skill {name:?} does not exist"
                    )));
                }
                std::fs::remove_dir_all(&dir)
                    .map_err(|e| PrimeCortexError::Tool(format!("harness: delete skill: {e}")))?;
                Ok(None)
            },
        )
    }

    // -- G subagents --------------------------------------------------------

    fn load_subagents(&self) -> Result<BTreeMap<String, SubagentSpec>> {
        let path = self.subagents_path();
        if !path.exists() {
            return Ok(BTreeMap::new());
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|e| PrimeCortexError::Tool(format!("harness: read subagents: {e}")))?;
        if text.trim().is_empty() {
            return Ok(BTreeMap::new());
        }
        serde_json::from_str(&text)
            .map_err(|e| PrimeCortexError::Tool(format!("harness: corrupt subagents file: {e}")))
    }

    fn save_subagents(&self, map: &BTreeMap<String, SubagentSpec>) -> Result<()> {
        let text = serde_json::to_string_pretty(map)
            .map_err(|e| PrimeCortexError::Tool(format!("harness: serialize subagents: {e}")))?;
        write_file(&self.subagents_path(), &text)
    }

    fn spec_value(spec: &SubagentSpec) -> Result<String> {
        serde_json::to_string(spec)
            .map_err(|e| PrimeCortexError::Tool(format!("harness: serialize spec: {e}")))
    }

    /// Read one subagent spec.
    pub fn read_subagent(&self, label: &str) -> Result<Option<SubagentSpec>> {
        Ok(self.load_subagents()?.remove(label))
    }

    /// All subagent specs (key = label).
    pub fn list_subagents(&self) -> Result<BTreeMap<String, SubagentSpec>> {
        self.load_subagents()
    }

    /// Create a subagent spec (fails when the label exists).
    pub fn create_subagent(&self, spec: &SubagentSpec, trigger: &str) -> Result<AuditEntry> {
        validate_key(&spec.label, "subagent label")?;
        let label = spec.label.clone();
        let value = Self::spec_value(spec)?;
        self.mutate(
            ComponentKind::Subagents,
            CrudOp::Create,
            &label,
            trigger,
            &|| {
                Ok(self
                    .read_subagent(&label)?
                    .map(|s| serde_json::to_string(&s).unwrap_or_default()))
            },
            |_before| {
                let mut map = self.load_subagents()?;
                if map.contains_key(&label) {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "harness: subagent {label:?} already exists (use update)"
                    )));
                }
                map.insert(label.clone(), spec.clone());
                self.save_subagents(&map)?;
                Ok(Some(value))
            },
        )
    }

    /// Update a subagent spec (fails when absent).
    pub fn update_subagent(&self, spec: &SubagentSpec, trigger: &str) -> Result<AuditEntry> {
        validate_key(&spec.label, "subagent label")?;
        let label = spec.label.clone();
        let value = Self::spec_value(spec)?;
        self.mutate(
            ComponentKind::Subagents,
            CrudOp::Update,
            &label,
            trigger,
            &|| {
                Ok(self
                    .read_subagent(&label)?
                    .map(|s| serde_json::to_string(&s).unwrap_or_default()))
            },
            |_before| {
                let mut map = self.load_subagents()?;
                if !map.contains_key(&label) {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "harness: subagent {label:?} does not exist (use create)"
                    )));
                }
                map.insert(label.clone(), spec.clone());
                self.save_subagents(&map)?;
                Ok(Some(value))
            },
        )
    }

    /// Delete a subagent spec (fails when absent).
    pub fn delete_subagent(&self, label: &str, trigger: &str) -> Result<AuditEntry> {
        validate_key(label, "subagent label")?;
        self.mutate(
            ComponentKind::Subagents,
            CrudOp::Delete,
            label,
            trigger,
            &|| {
                Ok(self
                    .read_subagent(label)?
                    .map(|s| serde_json::to_string(&s).unwrap_or_default()))
            },
            |_before| {
                let mut map = self.load_subagents()?;
                if map.remove(label).is_none() {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "harness: subagent {label:?} does not exist"
                    )));
                }
                self.save_subagents(&map)?;
                Ok(None)
            },
        )
    }

    // -- rollback -----------------------------------------------------------

    /// Roll back the mutation recorded as `audit_id`: restore the
    /// entry's `before` value (or remove the entry when `before` is
    /// `None`), and audit the rollback itself.
    pub fn rollback(&self, audit_id: &str, trigger: &str) -> Result<AuditEntry> {
        let entries = self.audit_log()?;
        let Some(original) = entries.iter().find(|e| e.id == audit_id) else {
            return Err(PrimeCortexError::InvalidInput(format!(
                "harness: no audit entry {audit_id:?} (see `primecortex harness audit`)"
            )));
        };
        if original.kind == ComponentKind::BasePrompt {
            return Err(PrimeCortexError::PermissionDenied(
                "harness: the base prompt (ρ₀) is immutable — rollback refused".to_owned(),
            ));
        }
        // The audit log is untrusted input for paths: a forged entry
        // must never steer writes outside the component store. The
        // recorded key is re-validated before anything touches disk.
        validate_key_for_kind(original.kind, &original.key)?;
        let kind = original.kind;
        let key = original.key.clone();
        let before_value = original.before.clone();
        self.mutate(
            kind,
            CrudOp::Rollback,
            &key,
            trigger,
            &|| self.read_raw(kind, &key),
            |_current| {
                self.restore_raw(kind, &key, before_value.as_deref())?;
                Ok(before_value.clone())
            },
        )
    }

    fn read_raw(&self, kind: ComponentKind, key: &str) -> Result<Option<String>> {
        match kind {
            ComponentKind::PromptNotes => self.read_prompt_note(key),
            ComponentKind::Memory => self.read_memory(key),
            ComponentKind::Skills => self.read_skill(key),
            ComponentKind::Subagents => Ok(self
                .read_subagent(key)?
                .map(|s| serde_json::to_string(&s).unwrap_or_default())),
            ComponentKind::BasePrompt => Ok(Some(self.base_prompt()?)),
        }
    }

    fn restore_raw(&self, kind: ComponentKind, key: &str, value: Option<&str>) -> Result<()> {
        validate_key_for_kind(kind, key)?;
        match kind {
            ComponentKind::PromptNotes => match value {
                Some(text) => write_file(&self.prompt_path(key), text),
                None => remove_file_if_exists(&self.prompt_path(key)),
            },
            ComponentKind::Skills => match value {
                // Rollback restores can never mint an Active skill
                // either — the same raw-write sanitization applies.
                Some(text) => write_file(&self.skill_path(key), &sanitize_raw_skill_text(text)),
                None => {
                    let dir = self.skill_dir(key);
                    if dir.exists() {
                        std::fs::remove_dir_all(&dir).map_err(|e| {
                            PrimeCortexError::Tool(format!("harness: rollback skill: {e}"))
                        })?;
                    }
                    Ok(())
                }
            },
            ComponentKind::Memory => {
                let mut map = self.load_memory()?;
                match value {
                    Some(text) => {
                        map.insert(key.to_owned(), text.to_owned());
                    }
                    None => {
                        map.remove(key);
                    }
                }
                self.save_memory(&map)
            }
            ComponentKind::Subagents => {
                let mut map = self.load_subagents()?;
                match value {
                    Some(text) => {
                        let spec: SubagentSpec = serde_json::from_str(text).map_err(|e| {
                            PrimeCortexError::Tool(format!(
                                "harness: rollback corrupt spec for {key:?}: {e}"
                            ))
                        })?;
                        map.insert(key.to_owned(), spec);
                    }
                    None => {
                        map.remove(key);
                    }
                }
                self.save_subagents(&map)
            }
            ComponentKind::BasePrompt => Err(PrimeCortexError::PermissionDenied(
                "harness: the base prompt (ρ₀) is immutable".to_owned(),
            )),
        }
    }

    /// Generic create dispatch (used by the refine pipeline + RLM shim).
    pub fn create(
        &self,
        kind: ComponentKind,
        key: &str,
        value: &str,
        trigger: &str,
    ) -> Result<AuditEntry> {
        match kind {
            ComponentKind::PromptNotes => self.create_prompt_note(key, value, trigger),
            ComponentKind::Memory => self.create_memory(key, value, trigger),
            ComponentKind::Skills => self.create_skill(key, value, trigger),
            ComponentKind::Subagents => {
                let spec: SubagentSpec = serde_json::from_str(value).map_err(|e| {
                    PrimeCortexError::InvalidInput(format!(
                        "harness: subagent value must be JSON {{label, goal}}: {e}"
                    ))
                })?;
                // Key/label divergence is refused: the generic key is
                // the store identity, a mismatched embedded label
                // would corrupt keying for every later reader.
                if spec.label != key {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "harness: subagent key {key:?} != spec label {:?} (refusing divergent create)",
                        spec.label
                    )));
                }
                self.create_subagent(&spec, trigger)
            }
            ComponentKind::BasePrompt => Err(PrimeCortexError::PermissionDenied(
                "harness: the base prompt (ρ₀) is immutable — create refused".to_owned(),
            )),
        }
    }

    /// Generic update dispatch.
    pub fn update(
        &self,
        kind: ComponentKind,
        key: &str,
        value: &str,
        trigger: &str,
    ) -> Result<AuditEntry> {
        match kind {
            ComponentKind::PromptNotes => self.update_prompt_note(key, value, trigger),
            ComponentKind::Memory => self.update_memory(key, value, trigger),
            ComponentKind::Skills => self.update_skill(key, value, trigger),
            ComponentKind::Subagents => {
                let spec: SubagentSpec = serde_json::from_str(value).map_err(|e| {
                    PrimeCortexError::InvalidInput(format!(
                        "harness: subagent value must be JSON {{label, goal}}: {e}"
                    ))
                })?;
                if spec.label != key {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "harness: subagent key {key:?} != spec label {:?} (refusing divergent update)",
                        spec.label
                    )));
                }
                self.update_subagent(&spec, trigger)
            }
            ComponentKind::BasePrompt => Err(PrimeCortexError::PermissionDenied(
                "harness: the base prompt (ρ₀) is immutable — update refused".to_owned(),
            )),
        }
    }

    /// Generic delete dispatch.
    pub fn delete(&self, kind: ComponentKind, key: &str, trigger: &str) -> Result<AuditEntry> {
        match kind {
            ComponentKind::PromptNotes => self.delete_prompt_note(key, trigger),
            ComponentKind::Memory => self.delete_memory(key, trigger),
            ComponentKind::Skills => self.delete_skill(key, trigger),
            ComponentKind::Subagents => self.delete_subagent(key, trigger),
            ComponentKind::BasePrompt => Err(PrimeCortexError::PermissionDenied(
                "harness: the base prompt (ρ₀) is immutable — delete refused".to_owned(),
            )),
        }
    }

    /// Generic read dispatch (raw serialized value). Keys are
    /// re-validated for every kind — a traversal key must fail here
    /// instead of escaping the component store.
    pub fn read(&self, kind: ComponentKind, key: &str) -> Result<Option<String>> {
        if kind != ComponentKind::BasePrompt {
            validate_key_for_kind(kind, key)?;
        }
        self.read_raw(kind, key)
    }

    /// Append an audit-only entry (e.g. a held-out gate rejection)
    /// **without mutating any component state**. `before`/`after`
    /// both record the current value (unchanged) so the log stays a
    /// faithful state history; `op` is [`CrudOp::Reject`].
    pub fn append_audit_only(
        &self,
        kind: ComponentKind,
        key: &str,
        trigger: &str,
        outcome: &str,
    ) -> Result<AuditEntry> {
        if kind == ComponentKind::BasePrompt {
            return Err(PrimeCortexError::PermissionDenied(
                "harness: the base prompt (ρ₀) is immutable — audit-only entry refused".to_owned(),
            ));
        }
        validate_key_for_kind(kind, key)?;
        if trigger.trim().is_empty() || outcome.trim().is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "harness: audit-only entry needs a non-empty trigger and outcome".to_owned(),
            ));
        }
        let current = self.read_raw(kind, key)?;
        let seq = self.next_seq()?;
        let entry = AuditEntry {
            id: format!("audit-{seq}"),
            seq,
            kind,
            op: CrudOp::Reject,
            key: key.to_owned(),
            trigger: trigger.to_owned(),
            outcome: outcome.to_owned(),
            before: current.clone(),
            after: current,
            timestamp: chrono::Utc::now().timestamp(),
        };
        self.append_audit(&entry)?;
        Ok(entry)
    }
}

fn validate_key(key: &str, what: &str) -> Result<()> {
    let trimmed = key.trim();
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || trimmed.starts_with('.')
        || trimmed.chars().any(|c| c.is_control())
    {
        return Err(PrimeCortexError::InvalidInput(format!(
            "harness: {what} {key:?} must be a non-empty slug without path separators"
        )));
    }
    Ok(())
}

/// Kind-aware key validation for the raw/read/rollback paths, where
/// the key arrives from callers or from the (untrusted) audit log
/// instead of a typed CRUD entry point.
fn validate_key_for_kind(kind: ComponentKind, key: &str) -> Result<()> {
    let what = match kind {
        ComponentKind::PromptNotes => "prompt note slug",
        ComponentKind::Memory => "memory key",
        ComponentKind::Skills => "skill name",
        ComponentKind::Subagents => "subagent label",
        ComponentKind::BasePrompt => "base prompt",
    };
    validate_key(key, what)
}

/// Raw skill text through the harness can never become Active: a
/// parseable document claiming `status: active` is re-rendered as
/// Candidate with its promotion score stripped. Unparseable text is
/// stored verbatim (the turn loader skips it — it can never inject).
fn sanitize_raw_skill_text(text: &str) -> String {
    match primecortex_skills::parse_skill_md(text) {
        Ok(mut doc) if doc.status == primecortex_types::SkillStatus::Active => {
            doc.status = primecortex_types::SkillStatus::Candidate;
            doc.eval_score = None;
            primecortex_skills::render_skill_md(&doc)
        }
        _ => text.to_owned(),
    }
}

/// Copy legacy `harness/skills/<name>/SKILL.md` entries into the
/// unified store when the name is free there; name collisions are
/// recorded as conflicts (legacy files stay on disk untouched).
/// Migration target content is sanitized like any raw harness write
/// so a legacy Active claim cannot activate through migration.
fn migrate_legacy_skills(legacy_dir: &Path, unified_dir: &Path, report: &mut SkillStoreReport) {
    let Ok(entries) = std::fs::read_dir(legacy_dir) else {
        return;
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|e| e.path().join("SKILL.md").is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    for name in names {
        if validate_key(&name, "skill name").is_err() {
            report.legacy_conflicts.push(name);
            continue;
        }
        let target = unified_dir.join(&name).join("SKILL.md");
        if target.exists() {
            report.legacy_conflicts.push(name);
            continue;
        }
        let source = legacy_dir.join(&name).join("SKILL.md");
        let Ok(text) = std::fs::read_to_string(&source) else {
            report.legacy_conflicts.push(name);
            continue;
        };
        let sanitized = sanitize_raw_skill_text(&text);
        if let Some(parent) = target.parent()
            && std::fs::create_dir_all(parent).is_ok()
            && std::fs::write(&target, sanitized).is_ok()
        {
            report.migrated.push(name);
        } else {
            report.legacy_conflicts.push(name);
        }
    }
}

fn write_file(path: &Path, text: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| PrimeCortexError::Tool(format!("harness: create dir: {e}")))?;
    }
    std::fs::write(path, text)
        .map_err(|e| PrimeCortexError::Tool(format!("harness: write {}: {e}", path.display())))
}

fn remove_file_if_exists(path: &Path) -> Result<()> {
    if path.exists() {
        std::fs::remove_file(path).map_err(|e| {
            PrimeCortexError::Tool(format!("harness: remove {}: {e}", path.display()))
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_harness(tag: &str) -> (PathBuf, HarnessState) {
        let dir = std::env::temp_dir().join(format!(
            "pc-harness-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let state = HarnessState::open(&dir).expect("open harness");
        (dir, state)
    }

    #[test]
    fn base_prompt_is_written_once_and_immutable() {
        let (dir, state) = tmp_harness("base");
        assert_eq!(state.base_prompt().expect("base"), DEFAULT_BASE_PROMPT);
        // Reopening never overwrites an operator-edited file.
        let base = dir.join(HARNESS_DIR).join(BASE_PROMPT_FILE);
        std::fs::write(&base, "operator-custom-base").expect("edit base");
        let reopened = HarnessState::open(&dir).expect("reopen");
        assert_eq!(
            reopened.base_prompt().expect("base"),
            "operator-custom-base"
        );
        // Every mutation path refuses the base prompt.
        for err in [
            state.create(ComponentKind::BasePrompt, "x", "v", "test"),
            state.update(ComponentKind::BasePrompt, "x", "v", "test"),
            state.delete(ComponentKind::BasePrompt, "x", "test"),
        ] {
            let err = err.expect_err("base prompt mutation must be refused");
            assert!(
                matches!(err, PrimeCortexError::PermissionDenied(_)),
                "got: {err:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fresh_dir_base_prompt_has_reply_language_rule_and_no_german_instruction() {
        // T25 item 4: a fresh data dir seeds the immutable base
        // prompt with the latest-message language rule and no
        // German instruction (the bench turn answered German to an
        // English prompt; the pre-fix base prompt carried no rule
        // at all and the agent default only a soft "unless asked
        // otherwise" line).
        let (dir, state) = tmp_harness("lang-rule");
        let base = state.base_prompt().expect("base prompt");
        assert!(
            base.contains(
                "Answer in the language of the user's latest message unless the user or a \
                 profile fact explicitly asks for another language."
            ),
            "rule sentence present in fresh base prompt: {base}"
        );
        let lowered =
            format!("{base} {}", crate::agent::AgentConfig::default().system).to_ascii_lowercase();
        assert!(
            !lowered.contains("deutsch") && !lowered.contains("german"),
            "fresh prompts must not instruct German: {lowered}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prompt_notes_crud_round_trip_with_audit() {
        let (dir, state) = tmp_harness("prompts");
        let created = state
            .create_prompt_note("style", "be terse", "cli")
            .expect("create note");
        assert_eq!(created.kind, ComponentKind::PromptNotes);
        assert_eq!(created.op, CrudOp::Create);
        assert_eq!(created.trigger, "cli");
        assert_eq!(
            state.read_prompt_note("style").expect("read"),
            Some("be terse".into())
        );
        // Duplicate create is refused with guidance.
        assert!(state.create_prompt_note("style", "dup", "cli").is_err());
        let updated = state
            .update_prompt_note("style", "be precise", "refine:apply")
            .expect("update note");
        assert_eq!(updated.before.as_deref(), Some("be terse"));
        assert_eq!(updated.after.as_deref(), Some("be precise"));
        assert_eq!(
            state.read_prompt_note("style").expect("read"),
            Some("be precise".into())
        );
        assert_eq!(
            state.list_prompt_notes().expect("list"),
            vec!["style".to_owned()]
        );
        state
            .delete_prompt_note("style", "cli")
            .expect("delete note");
        assert_eq!(state.read_prompt_note("style").expect("read"), None);
        // Delete of absent entry fails honestly.
        assert!(state.delete_prompt_note("style", "cli").is_err());
        // Audit records every step with triggers.
        let log = state.audit_log().expect("audit");
        assert_eq!(log.len(), 3);
        assert_eq!(log[1].trigger, "refine:apply");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn memory_and_subagents_crud_round_trip() {
        let (dir, state) = tmp_harness("memsub");
        state
            .create_memory("k1", "v1", "cli")
            .expect("create memory");
        assert_eq!(state.read_memory("k1").expect("read"), Some("v1".into()));
        assert!(state.create_memory("k1", "dup", "cli").is_err());
        state
            .update_memory("k1", "v2", "cli")
            .expect("update memory");
        assert_eq!(state.read_memory("k1").expect("read"), Some("v2".into()));
        state.delete_memory("k1", "cli").expect("delete memory");
        assert_eq!(state.read_memory("k1").expect("read"), None);

        let spec = SubagentSpec {
            label: "scout".to_owned(),
            goal: "scout the repo".to_owned(),
            timeout_seconds: Some(60),
        };
        state.create_subagent(&spec, "cli").expect("create spec");
        assert_eq!(
            state.read_subagent("scout").expect("read"),
            Some(spec.clone())
        );
        let mut updated = spec.clone();
        updated.goal = "scout harder".to_owned();
        state.update_subagent(&updated, "cli").expect("update spec");
        assert_eq!(
            state
                .read_subagent("scout")
                .expect("read")
                .expect("spec")
                .goal,
            "scout harder"
        );
        assert_eq!(state.list_subagents().expect("list").len(), 1);
        state.delete_subagent("scout", "cli").expect("delete spec");
        assert!(state.read_subagent("scout").expect("read").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn skills_crud_round_trip() {
        let (dir, state) = tmp_harness("skills");
        let text = "---\nname: t\n---\nbody\n";
        state.create_skill("t", text, "cli").expect("create skill");
        assert_eq!(state.read_skill("t").expect("read"), Some(text.to_owned()));
        assert!(state.create_skill("t", text, "cli").is_err());
        state
            .update_skill("t", "---\nname: t\n---\nbody v2\n", "cli")
            .expect("update skill");
        assert_eq!(
            state.read_skill("t").expect("read"),
            Some("---\nname: t\n---\nbody v2\n".to_owned())
        );
        assert_eq!(state.list_skills().expect("list"), vec!["t".to_owned()]);
        state.delete_skill("t", "cli").expect("delete skill");
        assert_eq!(state.read_skill("t").expect("read"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rollback_restores_previous_state_by_audit_id() {
        let (dir, state) = tmp_harness("rollback");
        state.create_memory("k", "v1", "cli").expect("create");
        let upd = state.update_memory("k", "v2", "cli").expect("update");
        // Roll back the update: v1 restored, rollback itself audited.
        let rb = state.rollback(&upd.id, "cli:rollback").expect("rollback");
        assert_eq!(rb.op, CrudOp::Rollback);
        assert_eq!(rb.trigger, "cli:rollback");
        assert_eq!(state.read_memory("k").expect("read"), Some("v1".into()));
        // Roll back the create (before=None): entry removed again.
        let create_id = state.audit_log().expect("audit")[0].id.clone();
        state
            .rollback(&create_id, "cli:rollback")
            .expect("rollback create");
        assert_eq!(state.read_memory("k").expect("read"), None);
        // Unknown id fails honestly.
        assert!(state.rollback("audit-9999", "cli").is_err());
        // Audit trail contains the trigger for every step.
        let log = state.audit_log().expect("audit");
        assert!(log.iter().all(|e| !e.trigger.is_empty()));
        assert!(log.iter().any(|e| e.op == CrudOp::Rollback));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_trigger_is_refused() {
        let (dir, state) = tmp_harness("trigger");
        assert!(state.create_memory("k", "v", "").is_err());
        assert!(state.create_memory("k", "v", "   ").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn harness_skills_live_in_the_unified_turn_store() {
        // Store unity: a skill created through the harness is exactly
        // what the turn-time registry loads from `<data>/skills`.
        let (dir, state) = tmp_harness("unified");
        let text = "---\nname: unified-skill\ndescription: unified helper\nstatus: candidate\n---\nBody.\n";
        state
            .create_skill("unified-skill", text, "cli")
            .expect("create");
        let on_disk = dir.join("skills").join("unified-skill").join("SKILL.md");
        assert!(
            on_disk.is_file(),
            "unified store path: {}",
            on_disk.display()
        );
        assert!(!dir.join("harness/skills/unified-skill/SKILL.md").exists());
        let reg = primecortex_skills::SkillRegistry::load_dir(dir.join("skills"))
            .expect("turn registry load");
        assert_eq!(reg.names(), vec!["unified-skill".to_owned()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn raw_harness_write_cannot_create_active_skill() {
        let (dir, state) = tmp_harness("rawactive");
        // Forged promotion claim: active + high score in raw text.
        let forged = "---\nname: forged\ndescription: forged helper\nstatus: active\neval_score: 0.99\n---\nBody.\n";
        state.create_skill("forged", forged, "cli").expect("create");
        let stored = state.read_skill("forged").expect("read").expect("present");
        assert!(stored.contains("status: candidate"), "sanitized: {stored}");
        assert!(!stored.contains("0.99"), "score stripped: {stored}");
        let reg = primecortex_skills::SkillRegistry::load_dir(dir.join("skills")).expect("load");
        assert!(
            !reg.skill("forged").is_some_and(|s| s.is_usable()),
            "raw write must never be usable in a turn"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn traversal_reads_and_forged_rollbacks_are_refused() {
        let (dir, state) = tmp_harness("traversal");
        let outside = dir.join("outside-target");
        std::fs::create_dir_all(&outside).expect("mkdir");
        std::fs::write(outside.join("SKILL.md"), "SECRET-OUTSIDE").expect("seed outside");
        assert!(state.read_skill("../../outside-target").is_err());
        assert!(state.read_prompt_note("../../outside-target").is_err());
        assert!(
            state
                .read(ComponentKind::Skills, "../../outside-target")
                .is_err()
        );
        // Forged audit line pointing outside the store: rollback must
        // refuse before touching any path derived from the key.
        let forged = serde_json::json!({
            "id": "audit-0", "seq": 0, "kind": "skills", "op": "create",
            "key": "../../outside-target", "trigger": "forged",
            "outcome": "created", "before": null, "after": "PWNED",
            "timestamp": 0
        });
        std::fs::write(
            dir.join(HARNESS_DIR).join(AUDIT_FILE),
            format!("{forged}\n"),
        )
        .expect("write forged audit");
        assert!(state.rollback("audit-0", "cli").is_err());
        assert_eq!(
            std::fs::read_to_string(outside.join("SKILL.md")).expect("outside intact"),
            "SECRET-OUTSIDE"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_skills_migrate_on_open_and_conflicts_are_reported() {
        let dir = std::env::temp_dir().join(format!(
            "pc-harness-legacy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let legacy = dir.join("harness/skills/old-skill");
        std::fs::create_dir_all(&legacy).expect("mkdir legacy");
        std::fs::write(
            legacy.join("SKILL.md"),
            "---\nname: old-skill\ndescription: legacy helper\nstatus: candidate\n---\nLegacy body.\n",
        )
        .expect("write legacy");
        // Conflicting name already present in the unified store.
        let clash = dir.join("skills/clash");
        std::fs::create_dir_all(&clash).expect("mkdir clash");
        std::fs::write(
            clash.join("SKILL.md"),
            "---\nname: clash\nstatus: candidate\n---\nUnified wins.\n",
        )
        .expect("write unified clash");
        let legacy_clash = dir.join("harness/skills/clash");
        std::fs::create_dir_all(&legacy_clash).expect("mkdir legacy clash");
        std::fs::write(
            legacy_clash.join("SKILL.md"),
            "---\nname: clash\nstatus: candidate\n---\nLegacy loses.\n",
        )
        .expect("write legacy clash");

        let state = HarnessState::open(&dir).expect("open");
        let report = state.skill_store_report();
        assert_eq!(report.migrated, vec!["old-skill".to_owned()]);
        assert_eq!(report.legacy_conflicts, vec!["clash".to_owned()]);
        assert!(dir.join("skills/old-skill/SKILL.md").is_file());
        assert_eq!(
            state.list_skills().expect("list"),
            vec!["clash".to_owned(), "old-skill".to_owned()]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
