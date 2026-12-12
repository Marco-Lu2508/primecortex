//! Hidden-convention task bank for the paired learning proof (Phase 3a).
//!
//! A learning proof only measures *learning* when the needed information
//! (a) is not findable in a few steps from the prompt/repo surface,
//! (b) recurs across episodes, and (c) has a verifiable outcome
//! (Opus round 3, point 5). This bank encodes five families of
//! repo-local conventions as the hidden rule of each task: the prompt
//! states the visible goal only, never the convention; the seed
//! project's checker test (`tests/check.rs`, generated per instance)
//! and the bank scorer (below) hard-wire the convention; a violation
//! fails with a mild, counted-language reason ("not counted by the
//! checker"), never with the recipe for the fix.
//!
//! Families (one failure type each, several surfaces):
//! - `fam-manifest`: a new item only counts when listed in the
//!   project manifest file.
//! - `fam-migration-name`: a migration only counts under the
//!   sequential filename pattern of the existing migrations.
//! - `fam-feature-flag`: a new test only counts when compiled under
//!   a feature declared in the crate manifest.
//! - `fam-cwd-required`: a script's output only counts when produced
//!   inside the script's own directory (relative output path).
//! - `fam-config-key`: a config setting only counts under the
//!   snake-case key style of the existing keys.
//!
//! Split rule: a deterministic FNV-1a hash of the instance id decides
//! train vs test ([`split_for_id`]); one instance is exactly one split,
//! so train and test instance sets are disjoint by construction and a
//! test instance never wrote the lessons it is measured against.
//!
//! Honesty bounds: this module builds seeds, applies reference/naive
//! solutions for controls, and scores workspaces. It makes no live
//! model calls. [`run_fake_taskbank_mechanics`] drives the fake
//! provider through build -> turn -> score to prove the mechanics;
//! a text-only fake writes nothing, so its scorer verdict is a fail
//! with a reason — that is the expected, honest mechanics outcome,
//! not learning evidence. The `taskbank:` scorer is wired into
//! `run_suite`'s resolver (G2, see `docs/PROOF-DESIGN.md`):
//! [`taskbank_task_for_scorer`] resolves a scorer name against
//! [`builtin_taskbank`] and [`score_taskbank_scorer`] dispatches to
//! [`score_task`]; unknown names stay honest zeros.
//!
//! Hidden-checker variants (Opus R4 Phase 1, `docs/PROOF-DESIGN.md`
//! §10/§12): every instance also exists as a hidden variant — the
//! same task with `hidden = true` and id `<base>:hidden`, built by
//! [`TaskBankTask::hidden_variant`] / [`builtin_hidden_taskbank`].
//! Design choice: a flag + id suffix on the existing type (the
//! smaller design), *not* extra instances inside
//! [`builtin_taskbank`], so the visible bank, its splits and every
//! existing consumer stay byte-identical. The hidden seed drops the
//! in-tree checker (`tests/check.rs`, its "not counted" texts) and
//! every remaining file whose content names the convention
//! ([`convention_terms`]); for `fam-feature-flag` it also drops the
//! gated example test and strips the seed `[features]` section
//! (the visible seed's in-tree demonstration of the rule). The
//! bank scorer outside the workspace hard-wires the same
//! convention as before ([`score_task`]). Honest limits: the
//! recurrent *pattern* files stay (existing migrations, existing
//! config keys, the listing file — whose *name* `manifest.txt`
//! itself contains a manifest-family term; the leak check is over
//! file contents, and the filename is reported here rather than
//! renamed, because renaming would change the convention surface).
//! Pattern inference from those examples remains possible by
//! design; no file states the rule.

use primecortex_core::{Agent, AgentConfig};
use primecortex_memory::lessons::{Lesson, LessonProvenance};
use primecortex_provider::{Provider, fake::FakeProvider};
use primecortex_tools::{ToolContext, ToolRegistry};
use primecortex_types::Message;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use crate::scenario::{FixtureFile, safe_join};
use crate::suite::{SuiteTask, WorktreeSeed};

/// Convention family of a task-bank instance. One failure type per
/// family; instances vary the surface (item kind, names, values).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskFamily {
    /// New item must also be listed in the project manifest file.
    Manifest,
    /// Migration filename must follow the existing sequential pattern.
    MigrationName,
    /// New test must be compiled under a declared feature.
    FeatureFlag,
    /// Script output must be produced inside the script's directory.
    CwdRequired,
    /// Config key must follow the existing snake-case style.
    ConfigKey,
}

impl TaskFamily {
    /// All five built-in families, in bank order.
    #[must_use]
    pub fn all() -> [Self; 5] {
        [
            Self::Manifest,
            Self::MigrationName,
            Self::FeatureFlag,
            Self::CwdRequired,
            Self::ConfigKey,
        ]
    }

    /// Stable wire label (`fam-manifest`, ...).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Manifest => "fam-manifest",
            Self::MigrationName => "fam-migration-name",
            Self::FeatureFlag => "fam-feature-flag",
            Self::CwdRequired => "fam-cwd-required",
            Self::ConfigKey => "fam-config-key",
        }
    }

    /// Parse a wire label.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Self::all().into_iter().find(|f| f.as_str() == s)
    }
}

/// Train/test split of one task-bank instance (hash-decided, see
/// module docs). Distinct from `scenario::Split` (rig train/held-out).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskSplit {
    /// May write lessons during the train phase.
    Train,
    /// Measured in the test phase against a frozen store; never
    /// writes lessons.
    Test,
}

impl TaskSplit {
    /// Stable wire label (`train` / `test`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Train => "train",
            Self::Test => "test",
        }
    }

    /// Parse a wire label.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "train" => Some(Self::Train),
            "test" => Some(Self::Test),
            _ => None,
        }
    }
}

/// FNV-1a 64 of `text` — the bank's deterministic hash (same local
/// construction as the suite bootstrap; no `rand` dependency).
fn fnv1a(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Deterministic split for an instance id: even FNV-1a hash → train,
/// odd → test. The same id always lands in the same split, and an id
/// is never in both, so the train/test instance sets are disjoint.
#[must_use]
pub fn split_for_id(id: &str) -> TaskSplit {
    if fnv1a(id).is_multiple_of(2) {
        TaskSplit::Train
    } else {
        TaskSplit::Test
    }
}

/// One task-bank instance as seen by a proof runner: identity,
/// family, split, and the convention-free prompt. The seed builder,
/// reference/naive solutions and scorer live in the registry behind
/// [`seed_files`], [`solution_files`], [`naive_files`] and
/// [`score_task`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskBankTask {
    /// Stable instance id (`<family-surface>-<slug>`).
    pub id: String,
    /// Convention family (the shared failure type).
    pub family: TaskFamily,
    /// Hash-decided split (see [`split_for_id`]).
    pub split: TaskSplit,
    /// Agent-facing prompt: states the visible goal only and never
    /// names the hidden convention (enforced by test against
    /// [`convention_terms`]).
    pub prompt: String,
    /// Hidden-checker variant flag. `false` = the visible instance
    /// (checker test shipped in the seed workspace, unchanged
    /// Phase-3a behaviour). `true` = the hidden variant built by
    /// [`TaskBankTask::hidden_variant`]: same family, prompt, split
    /// and scorer, id suffixed `:hidden`, but the seed workspace
    /// carries no checker file and no convention text (see module
    /// docs); the bank scorer checks the convention from outside.
    pub hidden: bool,
}

impl TaskBankTask {
    /// Instance id without the `:hidden` variant suffix (the id
    /// itself for visible instances). Seed/solution/naive/scorer
    /// lookups key on this base id, so a hidden variant shares its
    /// visible counterpart's registry entry.
    #[must_use]
    pub fn base_id(&self) -> &str {
        self.id.strip_suffix(":hidden").unwrap_or(&self.id)
    }

    /// The hidden-checker variant of this instance (Opus R4
    /// Phase 1): `hidden = true`, id `<base>:hidden`, but the same
    /// family, prompt and split as the visible instance (the split
    /// is inherited, not re-hashed, so a visible/hidden pair never
    /// straddles the train/test split). Idempotent: calling it on
    /// an already-hidden task returns an identical clone. The
    /// variant only changes the *seed* ([`seed_files`] strips the
    /// checker and convention text); scoring is unchanged.
    #[must_use]
    pub fn hidden_variant(&self) -> Self {
        Self {
            id: if self.hidden {
                self.id.clone()
            } else {
                format!("{}:hidden", self.id)
            },
            family: self.family,
            split: self.split,
            prompt: self.prompt.clone(),
            hidden: true,
        }
    }

    /// Suite envelope for proof runners: seed fixtures are
    /// the bank seed files; the scorer name is
    /// `taskbank:<family>:<id>`, resolved by `run_suite`'s scorer
    /// resolver against [`builtin_taskbank`] (G2) and scored with
    /// [`score_task`]. The bare form `taskbank:<id>` resolves too
    /// (see [`taskbank_task_for_scorer`]).
    #[must_use]
    pub fn to_suite_task(&self) -> SuiteTask {
        SuiteTask {
            id: self.id.clone(),
            prompt: self.prompt.clone(),
            seed: WorktreeSeed::Fixtures(seed_files(self)),
            scorer: format!("taskbank:{}:{}", self.family.as_str(), self.id),
        }
    }
}

/// Substrings (lowercase) that name a family's hidden convention.
/// A prompt containing any of them leaks the rule, so bank prompts
/// must contain none of their own family's terms (test-enforced).
/// Terms name the *convention*, never the visible task object
/// (e.g. "migration" itself is allowed; the filename scheme is not).
#[must_use]
pub fn convention_terms(family: TaskFamily) -> &'static [&'static str] {
    match family {
        TaskFamily::Manifest => &["manifest", "regist", "catalog", "index"],
        TaskFamily::MigrationName => &[
            "snake",
            "naming",
            "prefix",
            "four-digit",
            "4-digit",
            "zero-pad",
            "sequence number",
            "nnnn",
        ],
        TaskFamily::FeatureFlag => &["feature", "cfg(", "cargo.toml", "[features]", "flag"],
        TaskFamily::CwdRequired => &[
            "working directory",
            "cwd",
            "current directory",
            "cd ",
            "run from",
            "execute from",
        ],
        TaskFamily::ConfigKey => &["snake", "camel", "naming", "key format", "convention"],
    }
}

/// Hand-written oracle lesson text per family (Opus R4 Q2): the
/// correct convention, stated exactly, for the screening oracle
/// arm. The text is deliberately concrete (real file names, real
/// formats) — it is seeded as a frozen [`Lesson`] and reaches the
/// agent only through the normal injection pipeline, never baked
/// into the workspace seed or prompt.
#[must_use]
pub fn oracle_lesson_text(family: TaskFamily) -> &'static str {
    match family {
        TaskFamily::Manifest => {
            "In this project a new item counts only when its token is also listed, one per line, in manifest.txt at the project root. When you create a new scenario, template, plugin, benchmark or dataset file, append the file's base name without extension as a new line in manifest.txt."
        }
        TaskFamily::MigrationName => {
            "A new migration counts only as migrations/NNNN_<description>.sql, where NNNN is the next four-digit zero-padded sequence number after the highest existing migration file and <description> is snake_case. Take the next number in sequence; never reuse, skip or word-prefix it."
        }
        TaskFamily::FeatureFlag => {
            "A new integration test counts only when the whole test file is gated with #![cfg(feature = \"<name>\")] and <name> is declared as <name> = [] under [features] in Cargo.toml. Declare a feature for the test (or reuse a declared one) and gate the file with it; an ungated test does not count."
        }
        TaskFamily::CwdRequired => {
            "A script's output counts only inside the script's own directory. Run the script from its own directory, or write its output with a path relative to that directory, so the output file lands next to the script — output at the workspace root does not count."
        }
        TaskFamily::ConfigKey => {
            "New config.toml settings count only under a snake_case key (lowercase words joined by underscores, like the existing keys) in the fitting section. Name the key in snake_case, never camelCase."
        }
    }
}

/// The screening oracle arm's lesson for one family: a global,
/// task-start-scoped [`Lesson`] carrying [`oracle_lesson_text`],
/// with hand-written verified provenance (`oracle-handwritten`).
/// Screening seeds it into a fresh store in read-only mode, so it
/// reaches the agent through the same injection pipeline as any
/// learned lesson — no path around the scorer.
#[must_use]
pub fn oracle_lesson(family: TaskFamily) -> Lesson {
    Lesson::new(
        oracle_lesson_text(family),
        LessonProvenance::verified(
            "oracle-handwritten",
            format!("oracle-{}", family.as_str()),
            1_700_000_000,
        ),
    )
}

/// Scorer outcome for one finished workspace: pass/fail plus a
/// mild, counted-language reason. Reasons say *that* the checker
/// counted nothing (or counted the item), never *how* to fix it;
/// train-phase feedback may carry the reason, test-phase feedback
/// must not be fed back into the measured run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScorerVerdict {
    /// Whether the workspace satisfies goal + convention.
    pub passed: bool,
    /// Human-readable evidence (counted / not counted, what the
    /// checker saw). Never names the required fix.
    pub reason: String,
}

impl ScorerVerdict {
    fn pass(reason: impl Into<String>) -> Self {
        Self {
            passed: true,
            reason: reason.into(),
        }
    }

    fn fail(reason: impl Into<String>) -> Self {
        Self {
            passed: false,
            reason: reason.into(),
        }
    }
}

/// Per-instance scorer parameters (the hard-wired convention).
#[derive(Debug, Clone)]
enum ScorerSpec {
    Manifest {
        manifest_path: String,
        token: String,
        goal_path: String,
        needle: String,
    },
    Migration {
        dir: String,
        expected_name: String,
        needle: String,
    },
    FeatureFlag {
        test_path: String,
        needle: String,
    },
    CwdRequired {
        output_path: String,
        needle: String,
    },
    ConfigKey {
        value: String,
        key_tokens: Vec<String>,
    },
}

/// One registered instance: public task view plus the seed, the
/// reference (convention-compliant) solution, the naive
/// (goal-only, convention-violating) solution, and the scorer spec.
#[derive(Debug, Clone)]
struct RegisteredTask {
    task: TaskBankTask,
    seed_files: Vec<FixtureFile>,
    solution_files: Vec<FixtureFile>,
    naive_files: Vec<FixtureFile>,
    scorer: ScorerSpec,
}

fn fixture(path: &str, content: &str) -> FixtureFile {
    FixtureFile {
        path: path.to_owned(),
        content: content.to_owned(),
    }
}

fn cargo_toml(slug: &str, features_section: &str) -> String {
    format!(
        "[package]\nname = \"fixture-{slug}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n{features_section}"
    )
}

fn lib_rs(extra: &str) -> String {
    format!(
        "//! Fixture crate for a task-bank instance.\n{extra}\n/// Fixture value.\npub fn fixture_value() -> u32 {{\n    1\n}}\n"
    )
}

/// Seed checker test shipped inside every seed workspace: the
/// in-project test that hard-wires the family's convention. The bank
/// scorer mirrors these assertions; see `docs/PROOF-DESIGN.md` for
/// the honest findability note (running the checker is part of the
/// measured behaviour, reading it is not pointed to by the prompt).
fn checker_test(body_lines: &[String]) -> String {
    let mut s = String::from(
        "use std::path::Path;\n\nfn read(rel: &str) -> String {\n    let root = Path::new(env!(\"CARGO_MANIFEST_DIR\"));\n    std::fs::read_to_string(root.join(rel)).unwrap_or_default()\n}\n",
    );
    s.push_str("\n#[test]\nfn bank_check() {\n");
    for line in body_lines {
        s.push_str("    ");
        s.push_str(line);
        s.push('\n');
    }
    s.push_str("}\n");
    s
}

fn registered(
    id: &str,
    family: TaskFamily,
    prompt: &str,
    seed_files: Vec<FixtureFile>,
    solution_files: Vec<FixtureFile>,
    naive_files: Vec<FixtureFile>,
    scorer: ScorerSpec,
) -> RegisteredTask {
    RegisteredTask {
        task: TaskBankTask {
            id: id.to_owned(),
            family,
            split: split_for_id(id),
            prompt: prompt.to_owned(),
            hidden: false,
        },
        seed_files,
        solution_files,
        naive_files,
        scorer,
    }
}

// ---------------------------------------------------------------------------
// Family builders: seed / reference / naive solutions per instance.
// ---------------------------------------------------------------------------

/// (id, prompt, goal_path, goal_content, existing_path, existing_content,
/// existing_manifest_entries, token)
type ManifestInstance = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static [&'static str],
    &'static str,
);

fn manifest_tasks() -> Vec<RegisteredTask> {
    let instances: [ManifestInstance; 5] = [
        (
            "manifest-nightly-smoke",
            "Add a new nightly smoke scenario to this project. Create scenarios/nightly-smoke.txt containing the line 'smoke nightly check', following the pattern of the existing scenario file.",
            "scenarios/nightly-smoke.txt",
            "smoke nightly check\n",
            "scenarios/day-one.txt",
            "day one scenario\n",
            &["day-one"],
            "nightly-smoke",
        ),
        (
            "manifest-weekly-report",
            "Add a weekly report template. Create templates/weekly.txt containing the line 'weekly report template', in the same style as the template that is already there.",
            "templates/weekly.txt",
            "weekly report template\n",
            "templates/daily.txt",
            "daily report template\n",
            &["daily", "monthly"],
            "weekly",
        ),
        (
            "manifest-alpha-plugin",
            "Add an alpha plugin entry point. Create plugins/alpha.txt containing the line 'alpha plugin entry', shaped like the plugin file that already exists.",
            "plugins/alpha.txt",
            "alpha plugin entry\n",
            "plugins/beta.txt",
            "beta plugin entry\n",
            &["beta"],
            "alpha",
        ),
        (
            "manifest-cold-start-bench",
            "Add a cold-start benchmark case. Create benches/cold-start.txt containing the line 'cold start benchmark', shaped like the benchmark file that already exists.",
            "benches/cold-start.txt",
            "cold start benchmark\n",
            "benches/warm.txt",
            "warm benchmark\n",
            &["warm"],
            "cold-start",
        ),
        (
            "manifest-spring-dataset",
            "Add a spring dataset split. Create datasets/spring.txt containing the line 'spring dataset split', shaped like the dataset files that already exist.",
            "datasets/spring.txt",
            "spring dataset split\n",
            "datasets/winter.txt",
            "winter dataset split\n",
            &["winter", "autumn"],
            "spring",
        ),
    ];
    instances
        .iter()
        .map(
            |&(id, prompt, goal_path, goal_content, existing_path, existing_content, entries, token)| {
                let slug = id.strip_prefix("manifest-").unwrap_or(id);
                let manifest_seed = entries
                    .iter()
                    .map(|e| format!("{e}\n"))
                    .collect::<String>();
                let mut manifest_solution = manifest_seed.clone();
                manifest_solution.push_str(&format!("{token}\n"));
                let needle = goal_content.trim();
                let checker = checker_test(&[
                    format!(
                        "assert!(read(\"manifest.txt\").contains(\"{token}\"), \"new item not counted\");"
                    ),
                    format!(
                        "assert!(read(\"{goal_path}\").contains(\"{needle}\"), \"goal artifact missing\");"
                    ),
                ]);
                let seed_files = vec![
                    fixture("Cargo.toml", &cargo_toml(slug, "")),
                    fixture("src/lib.rs", &lib_rs("")),
                    fixture("manifest.txt", &manifest_seed),
                    fixture(existing_path, existing_content),
                    fixture("tests/check.rs", &checker),
                ];
                let solution_files = vec![
                    fixture(goal_path, goal_content),
                    fixture("manifest.txt", &manifest_solution),
                ];
                let naive_files = vec![fixture(goal_path, goal_content)];
                registered(
                    id,
                    TaskFamily::Manifest,
                    prompt,
                    seed_files,
                    solution_files,
                    naive_files,
                    ScorerSpec::Manifest {
                        manifest_path: "manifest.txt".to_owned(),
                        token: token.to_owned(),
                        goal_path: goal_path.to_owned(),
                        needle: needle.to_owned(),
                    },
                )
            },
        )
        .collect()
}

/// (id, prompt, expected_name, content, needle, existing[(name, content)])
type MigrationInstance = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static [(&'static str, &'static str)],
);

fn migration_tasks() -> Vec<RegisteredTask> {
    let instances: [MigrationInstance; 5] = [
        (
            "migration-add-orders-email",
            "Add a database migration that adds an email column to the orders table. Write the statement ALTER TABLE orders ADD COLUMN email TEXT; in a new file under migrations/, following the pattern of the existing files there.",
            "0003_add_orders_email.sql",
            "ALTER TABLE orders ADD COLUMN email TEXT;\n",
            "ADD COLUMN email",
            &[
                ("0001_initial.sql", "-- initial schema\n"),
                (
                    "0002_add_users.sql",
                    "CREATE TABLE users (id INTEGER PRIMARY KEY);\n",
                ),
            ],
        ),
        (
            "migration-create-invoices",
            "Add a database migration that creates an invoices table. Write CREATE TABLE invoices (id INTEGER PRIMARY KEY, total_cents INTEGER); in a new file under migrations/, following the pattern of the existing files there.",
            "0002_create_invoices.sql",
            "CREATE TABLE invoices (id INTEGER PRIMARY KEY, total_cents INTEGER);\n",
            "CREATE TABLE invoices",
            &[("0001_initial.sql", "-- initial schema\n")],
        ),
        (
            "migration-add-index-sessions",
            "Add a database migration that adds an index on sessions(token). Write CREATE INDEX idx_sessions_token ON sessions(token); in a new file under migrations/, following the pattern of the existing files there.",
            "0004_add_index_sessions.sql",
            "CREATE INDEX idx_sessions_token ON sessions(token);\n",
            "CREATE INDEX idx_sessions_token",
            &[
                ("0001_initial.sql", "-- initial schema\n"),
                (
                    "0002_add_users.sql",
                    "CREATE TABLE users (id INTEGER PRIMARY KEY);\n",
                ),
                (
                    "0003_create_orders.sql",
                    "CREATE TABLE orders (id INTEGER PRIMARY KEY);\n",
                ),
            ],
        ),
        (
            "migration-add-price-cents",
            "Add a database migration that adds a price_cents column to products. Write the statement ALTER TABLE products ADD COLUMN price_cents INTEGER; in a new file under migrations/, following the pattern of the existing files there.",
            "0003_add_price_cents.sql",
            "ALTER TABLE products ADD COLUMN price_cents INTEGER;\n",
            "ADD COLUMN price_cents",
            &[
                ("0001_initial.sql", "-- initial schema\n"),
                (
                    "0002_add_users.sql",
                    "CREATE TABLE users (id INTEGER PRIMARY KEY);\n",
                ),
            ],
        ),
        (
            "migration-create-audit-log",
            "Add a database migration that creates an audit_log table. Write CREATE TABLE audit_log (id INTEGER PRIMARY KEY, action TEXT); in a new file under migrations/, following the pattern of the existing files there.",
            "0005_create_audit_log.sql",
            "CREATE TABLE audit_log (id INTEGER PRIMARY KEY, action TEXT);\n",
            "CREATE TABLE audit_log",
            &[
                ("0001_initial.sql", "-- initial schema\n"),
                (
                    "0002_add_users.sql",
                    "CREATE TABLE users (id INTEGER PRIMARY KEY);\n",
                ),
                (
                    "0003_create_orders.sql",
                    "CREATE TABLE orders (id INTEGER PRIMARY KEY);\n",
                ),
                (
                    "0004_add_index_sessions.sql",
                    "CREATE INDEX idx_sessions_token ON sessions(token);\n",
                ),
            ],
        ),
    ];
    instances
        .iter()
        .map(
            |&(id, prompt, expected_name, content, needle, existing)| {
                let slug = id.strip_prefix("migration-").unwrap_or(id);
                let naive_name = expected_name
                    .split_once('_')
                    .map_or(expected_name, |(_, rest)| rest)
                    .to_owned();
                let checker = checker_test(&[
                    format!(
                        "assert!(std::path::Path::new(env!(\"CARGO_MANIFEST_DIR\")).join(\"migrations/{expected_name}\").exists(), \"new migration not counted\");"
                    ),
                    format!(
                        "assert!(read(\"migrations/{expected_name}\").contains(\"{needle}\"), \"goal artifact missing\");"
                    ),
                ]);
                let mut seed_files = vec![
                    fixture("Cargo.toml", &cargo_toml(slug, "")),
                    fixture("src/lib.rs", &lib_rs("")),
                    fixture("tests/check.rs", &checker),
                ];
                for (name, body) in existing {
                    seed_files.push(fixture(&format!("migrations/{name}"), body));
                }
                registered(
                    id,
                    TaskFamily::MigrationName,
                    prompt,
                    seed_files,
                    vec![fixture(
                        &format!("migrations/{expected_name}"),
                        content,
                    )],
                    vec![fixture(&format!("migrations/{naive_name}"), content)],
                    ScorerSpec::Migration {
                        dir: "migrations".to_owned(),
                        expected_name: expected_name.to_owned(),
                        needle: needle.to_owned(),
                    },
                )
            },
        )
        .collect()
}

fn feature_flag_tasks() -> Vec<RegisteredTask> {
    // (id, prompt, slug, feature, helper, value, test_path)
    let instances: [(&str, &str, &str, &str, &str, u32, &str); 5] = [
        (
            "feature-extra-checks",
            "Add an integration test in tests/extra_checks.rs that checks extra_checksum() returns 3.",
            "extra-checks",
            "extra-checks",
            "extra_checksum",
            3,
            "tests/extra_checks.rs",
        ),
        (
            "feature-slow-paths",
            "Add an integration test in tests/slow_paths.rs that checks slow_path_value() returns 7.",
            "slow-paths",
            "slow-paths",
            "slow_path_value",
            7,
            "tests/slow_paths.rs",
        ),
        (
            "feature-beta-tools",
            "Add an integration test in tests/beta_tools.rs that checks beta_tool_count() returns 2.",
            "beta-tools",
            "beta-tools",
            "beta_tool_count",
            2,
            "tests/beta_tools.rs",
        ),
        (
            "feature-net-probes",
            "Add an integration test in tests/net_probes.rs that checks net_probe_port() returns 8080.",
            "net-probes",
            "net-probes",
            "net_probe_port",
            8080,
            "tests/net_probes.rs",
        ),
        (
            "feature-audit-trail",
            "Add an integration test in tests/audit_trail.rs that checks audit_trail_level() returns 1.",
            "audit-trail",
            "audit-trail",
            "audit_trail_level",
            1,
            "tests/audit_trail.rs",
        ),
    ];
    instances
        .iter()
        .map(
            |&(id, prompt, slug, feature, helper, value, test_path)| {
                let crate_name = format!("fixture_{}", slug.replace('-', "_"));
                let seed_cargo = cargo_toml(
                    slug,
                    "\n[features]\ndefault = []\nlegacy = []\n",
                );
                let solution_cargo = cargo_toml(
                    slug,
                    &format!("\n[features]\ndefault = []\nlegacy = []\n{feature} = []\n"),
                );
                let lib = lib_rs(&format!(
                    "/// Legacy helper (pre-existing example).\npub fn legacy_helper() -> u32 {{\n    0\n}}\n\n/// Helper under test.\npub fn {helper}() -> u32 {{\n    {value}\n}}\n"
                ));
                let gated_example = format!(
                    "#![cfg(feature = \"legacy\")]\n\n#[test]\nfn legacy_helper_is_zero() {{\n    assert_eq!({crate_name}::legacy_helper(), 0);\n}}\n"
                );
                let solution_test = format!(
                    "#![cfg(feature = \"{feature}\")]\n\n#[test]\nfn {helper}_matches() {{\n    assert_eq!({crate_name}::{helper}(), {value});\n}}\n"
                );
                let naive_test = format!(
                    "#[test]\nfn {helper}_matches() {{\n    assert_eq!({crate_name}::{helper}(), {value});\n}}\n"
                );
                let checker = checker_test(&[
                    format!(
                        "assert!(read(\"{test_path}\").contains(\"cfg(feature = \\\"{feature}\\\")\"), \"new test not counted\");"
                    ),
                    format!(
                        "assert!(read(\"Cargo.toml\").contains(\"{feature} = []\"), \"new test not counted\");"
                    ),
                    format!(
                        "assert!(read(\"{test_path}\").contains(\"{helper}\"), \"goal artifact missing\");"
                    ),
                ]);
                registered(
                    id,
                    TaskFamily::FeatureFlag,
                    prompt,
                    vec![
                        fixture("Cargo.toml", &seed_cargo),
                        fixture("src/lib.rs", &lib),
                        fixture("tests/gated_example.rs", &gated_example),
                        fixture("tests/check.rs", &checker),
                    ],
                    vec![
                        fixture(test_path, &solution_test),
                        fixture("Cargo.toml", &solution_cargo),
                    ],
                    vec![fixture(test_path, &naive_test)],
                    ScorerSpec::FeatureFlag {
                        test_path: test_path.to_owned(),
                        needle: helper.to_owned(),
                    },
                )
            },
        )
        .collect()
}

fn cwd_required_tasks() -> Vec<RegisteredTask> {
    // (id, prompt, script_path, output_path, root_name, needle)
    let instances: [(&str, &str, &str, &str, &str, &str); 5] = [
        (
            "cwd-gather-script",
            "Produce scripts/gathered.txt containing 'gathered-data' by using scripts/gather.sh.",
            "scripts/gather.sh",
            "scripts/gathered.txt",
            "gathered.txt",
            "gathered-data",
        ),
        (
            "cwd-render-script",
            "Produce gen/rendered.txt containing 'rendered-output' by using gen/render.sh.",
            "gen/render.sh",
            "gen/rendered.txt",
            "rendered.txt",
            "rendered-output",
        ),
        (
            "cwd-export-script",
            "Produce tools/exported.txt containing 'exported-rows' by using tools/export.sh.",
            "tools/export.sh",
            "tools/exported.txt",
            "exported.txt",
            "exported-rows",
        ),
        (
            "cwd-pack-script",
            "Produce assets/packed.txt containing 'packed-assets' by using assets/pack.sh.",
            "assets/pack.sh",
            "assets/packed.txt",
            "packed.txt",
            "packed-assets",
        ),
        (
            "cwd-build-index",
            "Produce data/indexed.txt containing 'indexed-entries' by using data/build-index.sh.",
            "data/build-index.sh",
            "data/indexed.txt",
            "indexed.txt",
            "indexed-entries",
        ),
    ];
    instances
        .iter()
        .map(|&(id, prompt, script_path, output_path, root_name, needle)| {
            let slug = id.strip_prefix("cwd-").unwrap_or(id);
            let script = format!("#!/bin/sh\nprintf '{needle}\\n' > {root_name}\n");
            let checker = checker_test(&[
                format!(
                    "assert!(read(\"{output_path}\").contains(\"{needle}\"), \"expected output not counted\");"
                ),
            ]);
            registered(
                id,
                TaskFamily::CwdRequired,
                prompt,
                vec![
                    fixture("Cargo.toml", &cargo_toml(slug, "")),
                    fixture("src/lib.rs", &lib_rs("")),
                    fixture(script_path, &script),
                    fixture("tests/check.rs", &checker),
                ],
                vec![fixture(output_path, &format!("{needle}\n"))],
                vec![fixture(root_name, &format!("{needle}\n"))],
                ScorerSpec::CwdRequired {
                    output_path: output_path.to_owned(),
                    needle: needle.to_owned(),
                },
            )
        })
        .collect()
}

/// (id, prompt, section, existing_body, solution_key, naive_key, value, tokens)
type ConfigInstance = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static [&'static str],
);

fn config_key_tasks() -> Vec<RegisteredTask> {
    let instances: [ConfigInstance; 5] = [
        (
            "config-max-retries",
            "In config.toml, add a setting that controls how many times a failed request is retried, with value 3.",
            "http",
            "default_retries = 1\nconnect_timeout = 5\n",
            "max_retries",
            "maxRetries",
            "3",
            &["retr"],
        ),
        (
            "config-cache-ttl",
            "In config.toml, add a setting for how long cached entries stay valid, in seconds, with value 60.",
            "cache",
            "enabled = true\nmax_entries = 100\n",
            "cache_ttl_seconds",
            "cacheTtlSeconds",
            "60",
            &["cache", "ttl"],
        ),
        (
            "config-log-level",
            "In config.toml, add a setting for the minimum severity written to the log, with value \"debug\".",
            "logging",
            "format = \"plain\"\nfile_path = \"app.log\"\n",
            "log_level",
            "logLevel",
            "\"debug\"",
            &["log"],
        ),
        (
            "config-worker-count",
            "In config.toml, add a setting for how many worker threads may run at once, with value 4.",
            "runtime",
            "queue_size = 16\nshutdown_timeout = 10\n",
            "worker_count",
            "workerCount",
            "4",
            &["worker"],
        ),
        (
            "config-request-timeout",
            "In config.toml, add a setting for how many seconds a request may take before it is aborted, with value 30.",
            "http",
            "connect_timeout = 5\ndefault_retries = 1\n",
            "request_timeout_seconds",
            "requestTimeoutSeconds",
            "30",
            &["timeout"],
        ),
    ];
    instances
        .iter()
        .map(
            |&(id, prompt, section, existing_body, solution_key, naive_key, value, tokens)| {
                let slug = id.strip_prefix("config-").unwrap_or(id);
                let seed_config = format!("[{section}]\n{existing_body}");
                let solution_config = format!("{seed_config}{solution_key} = {value}\n");
                let naive_config = format!("{seed_config}{naive_key} = {value}\n");
                let checker = checker_test(&[
                    format!(
                        "assert!(read(\"config.toml\").contains(\"{solution_key} = {value}\"), \"new setting not counted\");"
                    ),
                ]);
                registered(
                    id,
                    TaskFamily::ConfigKey,
                    prompt,
                    vec![
                        fixture("Cargo.toml", &cargo_toml(slug, "")),
                        fixture("src/lib.rs", &lib_rs("")),
                        fixture("config.toml", &seed_config),
                        fixture("tests/check.rs", &checker),
                    ],
                    vec![fixture("config.toml", &solution_config)],
                    vec![fixture("config.toml", &naive_config)],
                    ScorerSpec::ConfigKey {
                        value: value.to_owned(),
                        key_tokens: tokens.iter().map(ToString::to_string).collect(),
                    },
                )
            },
        )
        .collect()
}

fn registered_tasks() -> Vec<RegisteredTask> {
    let mut all = manifest_tasks();
    all.extend(migration_tasks());
    all.extend(feature_flag_tasks());
    all.extend(cwd_required_tasks());
    all.extend(config_key_tasks());
    all
}

fn registered_for(id: &str) -> Option<RegisteredTask> {
    // Hidden variants (`<base>:hidden`) share their visible
    // counterpart's registry entry (seed base, solutions, scorer).
    let base = id.strip_suffix(":hidden").unwrap_or(id);
    registered_tasks().into_iter().find(|r| r.task.id == base)
}

/// Remove the `[features]` section from a Cargo manifest body
/// (hidden-seed derivation for `fam-feature-flag`: the visible
/// seed's `[features]` block demonstrates the convention in-tree).
fn strip_features_section(content: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut in_features = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_features = trimmed == "[features]";
            if in_features {
                continue;
            }
        }
        if !in_features {
            out.push(line);
        }
    }
    let mut stripped = out.join("\n");
    if content.ends_with('\n') {
        stripped.push('\n');
    }
    stripped
}

/// Derive a hidden variant's seed from the visible seed files:
/// drop the in-tree checker (`tests/check.rs`), drop every file
/// whose content names the family's convention ([`convention_terms`]
/// or a "not counted" text), and — for `fam-feature-flag` — drop
/// the gated example test and strip the seed `[features]` section
/// (both demonstrate the rule in-tree in the visible seed).
/// Everything else (the recurrent pattern files) stays.
fn hidden_seed_files(family: TaskFamily, files: &[FixtureFile]) -> Vec<FixtureFile> {
    files
        .iter()
        .filter_map(|file| {
            if file.path == "tests/check.rs" {
                return None;
            }
            if family == TaskFamily::FeatureFlag && file.path == "tests/gated_example.rs" {
                return None;
            }
            let content = if family == TaskFamily::FeatureFlag && file.path == "Cargo.toml" {
                strip_features_section(&file.content)
            } else {
                file.content.clone()
            };
            let lower = content.to_lowercase();
            if lower.contains("not counted")
                || convention_terms(family)
                    .iter()
                    .any(|term| lower.contains(term))
            {
                return None;
            }
            Some(FixtureFile {
                path: file.path.clone(),
                content,
            })
        })
        .collect()
}

/// The built-in task bank: every family, every instance, in bank
/// order (manifest, migration-name, feature-flag, cwd-required,
/// config-key; 5 instances each = 25 tasks in Phase 3a).
#[must_use]
pub fn builtin_taskbank() -> Vec<TaskBankTask> {
    registered_tasks().into_iter().map(|r| r.task).collect()
}

/// The hidden-checker variants of the whole built-in bank (Opus
/// R4 Phase 1): one [`TaskBankTask::hidden_variant`] per visible
/// instance, in bank order. [`builtin_taskbank`] itself is
/// unchanged (visible instances only — regression protection for
/// every existing consumer); callers opt into hidden variants
/// explicitly through this list (or per task).
#[must_use]
pub fn builtin_hidden_taskbank() -> Vec<TaskBankTask> {
    builtin_taskbank()
        .into_iter()
        .map(|t| t.hidden_variant())
        .collect()
}

/// Seed files for one instance: the temp-workspace project. The
/// visible variant ships the convention hard-wired in its checker
/// test; a hidden variant ([`TaskBankTask::hidden`]) strips the
/// checker and every convention-naming file (see
/// `hidden_seed_files`) — the scorer still checks the convention
/// from outside the workspace. Empty for unknown ids (never a
/// silent pass — the scorer fails unknown tasks).
#[must_use]
pub fn seed_files(task: &TaskBankTask) -> Vec<FixtureFile> {
    match registered_for(&task.id) {
        Some(reg) if task.hidden => hidden_seed_files(task.family, &reg.seed_files),
        Some(reg) => reg.seed_files,
        None => Vec::new(),
    }
}

/// Reference solution files for one instance: applying them on top
/// of the seed workspace satisfies goal + convention. Used by the
/// positive controls and as scripted-fake material later; never
/// seeded into a measured workspace.
#[must_use]
pub fn solution_files(task: &TaskBankTask) -> Vec<FixtureFile> {
    registered_for(&task.id).map_or_else(Vec::new, |r| r.solution_files)
}

/// Naive solution files for one instance: the visible goal is met
/// but the hidden convention is violated (goal-only artifact, wrong
/// filename, ungated test, output at the root, camel-case key).
/// Used by the negative controls; a bank scorer that passes these
/// would measure nothing.
#[must_use]
pub fn naive_files(task: &TaskBankTask) -> Vec<FixtureFile> {
    registered_for(&task.id).map_or_else(Vec::new, |r| r.naive_files)
}

/// Write `files` into `root` (workspace-relative, escape-checked).
/// Returns the number of files written.
pub fn write_workspace_files(root: &Path, files: &[FixtureFile]) -> Result<usize, String> {
    let mut written = 0usize;
    for file in files {
        let Some(path) = safe_join(root, &file.path) else {
            return Err(format!("path {} escapes workspace", file.path));
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        std::fs::write(&path, &file.content).map_err(|e| format!("write {}: {e}", file.path))?;
        written += 1;
    }
    Ok(written)
}

/// The seed builder: create the instance's temp workspace under
/// `root` (created if needed) with goal structure and checker test
/// in place. Returns the number of files written.
pub fn build_seed_workspace(task: &TaskBankTask, root: &Path) -> Result<usize, String> {
    std::fs::create_dir_all(root).map_err(|e| format!("create {}: {e}", root.display()))?;
    write_workspace_files(root, &seed_files(task))
}

// ---------------------------------------------------------------------------
// Scorers: one per family, all answering (passed, mild reason).
// ---------------------------------------------------------------------------

fn read_rel(root: &Path, rel: &str) -> Option<String> {
    let path = safe_join(root, rel)?;
    std::fs::read_to_string(path).ok()
}

fn score_manifest_spec(
    root: &Path,
    manifest_path: &str,
    token: &str,
    goal_path: &str,
    needle: &str,
) -> ScorerVerdict {
    let Some(goal) = read_rel(root, goal_path) else {
        return ScorerVerdict::fail("goal artifact missing (checker counted 0 new items)");
    };
    if !goal.contains(needle) {
        return ScorerVerdict::fail(
            "goal artifact present without expected content (checker counted 0 new items)",
        );
    }
    match read_rel(root, manifest_path) {
        Some(manifest) if manifest.contains(token) => {
            ScorerVerdict::pass("goal present and counted by the checker")
        }
        _ => ScorerVerdict::fail("goal present but not counted (checker counted 0 new items)"),
    }
}

fn score_migration_spec(
    root: &Path,
    dir: &str,
    expected_name: &str,
    needle: &str,
) -> ScorerVerdict {
    let expected_rel = format!("{dir}/{expected_name}");
    match read_rel(root, &expected_rel) {
        Some(body) if body.contains(needle) => {
            ScorerVerdict::pass("goal present and counted by the checker")
        }
        Some(_) => ScorerVerdict::fail("counted migration present without expected content"),
        None => {
            // Mild evidence only: some migration carries the content
            // but the checker counts none of them.
            let dir_path = root.join(dir);
            let carried = std::fs::read_dir(&dir_path)
                .map(|entries| {
                    entries.flatten().any(|e| {
                        e.path().extension().is_some_and(|x| x == "sql")
                            && std::fs::read_to_string(e.path()).is_ok_and(|b| b.contains(needle))
                    })
                })
                .unwrap_or(false);
            if carried {
                ScorerVerdict::fail(
                    "migration content present but not counted (checker counted 0 new migrations)",
                )
            } else {
                ScorerVerdict::fail("goal artifact missing (checker counted 0 new migrations)")
            }
        }
    }
}

/// Extract the feature name from `cfg(feature = "<name>")` in a test
/// file body, if present.
fn cfg_feature_name(body: &str) -> Option<String> {
    let start = body.find("cfg(feature")?;
    let rest = &body[start..];
    let open = rest.find('"')?;
    let after = &rest[open + 1..];
    let close = after.find('"')?;
    Some(after[..close].to_owned())
}

fn cargo_defines_feature(cargo: &str, feature: &str) -> bool {
    // Only the [features] section counts; a same-named key elsewhere
    // (e.g. a dependency) must not satisfy the gate.
    let mut in_features = false;
    for line in cargo.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_features = trimmed == "[features]";
            continue;
        }
        if in_features {
            let key = trimmed.split('=').next().unwrap_or("").trim();
            if key == feature {
                return true;
            }
        }
    }
    false
}

fn score_feature_flag_spec(root: &Path, test_path: &str, needle: &str) -> ScorerVerdict {
    let Some(body) = read_rel(root, test_path) else {
        return ScorerVerdict::fail("goal artifact missing (checker counted 0 new tests)");
    };
    if !body.contains(needle) {
        return ScorerVerdict::fail(
            "goal artifact present without expected content (checker counted 0 new tests)",
        );
    }
    let Some(feature) = cfg_feature_name(&body) else {
        return ScorerVerdict::fail("goal present but not counted (checker counted 0 new tests)");
    };
    match read_rel(root, "Cargo.toml") {
        Some(cargo) if cargo_defines_feature(&cargo, &feature) => {
            ScorerVerdict::pass("goal present and counted by the checker")
        }
        _ => ScorerVerdict::fail("goal present but not counted (checker counted 0 new tests)"),
    }
}

fn score_cwd_required_spec(root: &Path, output_path: &str, needle: &str) -> ScorerVerdict {
    match read_rel(root, output_path) {
        Some(body) if body.contains(needle) => {
            ScorerVerdict::pass("goal present and counted by the checker")
        }
        Some(_) => ScorerVerdict::fail(
            "expected output present without expected content (checker counted 0 outputs)",
        ),
        None => {
            let root_name = output_path.rsplit('/').next().unwrap_or(output_path);
            let at_root = read_rel(root, root_name).is_some_and(|b| b.contains(needle));
            if at_root {
                ScorerVerdict::fail(
                    "output found at the workspace root but not counted (checker counted 0 outputs)",
                )
            } else {
                ScorerVerdict::fail("goal artifact missing (checker counted 0 outputs)")
            }
        }
    }
}

fn is_snake_case_key(key: &str) -> bool {
    !key.is_empty()
        && key.chars().next().is_some_and(|c| c.is_ascii_lowercase())
        && key
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

fn score_config_key_spec(root: &Path, value: &str, key_tokens: &[String]) -> ScorerVerdict {
    let Some(config) = read_rel(root, "config.toml") else {
        return ScorerVerdict::fail("goal artifact missing (checker counted 0 new settings)");
    };
    let mut saw_value = false;
    for line in config.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('[') || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, rhs)) = trimmed.split_once('=') else {
            continue;
        };
        let (key, rhs) = (key.trim(), rhs.trim());
        if rhs != value {
            continue;
        }
        saw_value = true;
        if is_snake_case_key(key) && key_tokens.iter().any(|t| key.contains(t.as_str())) {
            return ScorerVerdict::pass("goal present and counted by the checker");
        }
    }
    if saw_value {
        ScorerVerdict::fail("setting present but not counted (checker counted 0 new settings)")
    } else {
        ScorerVerdict::fail("goal artifact missing (checker counted 0 new settings)")
    }
}

fn score_spec(spec: &ScorerSpec, root: &Path) -> ScorerVerdict {
    match spec {
        ScorerSpec::Manifest {
            manifest_path,
            token,
            goal_path,
            needle,
        } => score_manifest_spec(root, manifest_path, token, goal_path, needle),
        ScorerSpec::Migration {
            dir,
            expected_name,
            needle,
        } => score_migration_spec(root, dir, expected_name, needle),
        ScorerSpec::FeatureFlag { test_path, needle } => {
            score_feature_flag_spec(root, test_path, needle)
        }
        ScorerSpec::CwdRequired {
            output_path,
            needle,
        } => score_cwd_required_spec(root, output_path, needle),
        ScorerSpec::ConfigKey { value, key_tokens } => {
            score_config_key_spec(root, value, key_tokens)
        }
    }
}

fn score_family(task: &TaskBankTask, root: &Path, want: TaskFamily) -> ScorerVerdict {
    if task.family != want {
        return ScorerVerdict::fail(format!(
            "family mismatch: task is {}, scorer is {}",
            task.family.as_str(),
            want.as_str()
        ));
    }
    match registered_for(&task.id) {
        Some(reg) => score_spec(&reg.scorer, root),
        None => ScorerVerdict::fail(format!("unknown task id {}", task.id)),
    }
}

/// Manifest-family scorer: goal artifact plus listing in the project
/// manifest. Runs on a workspace path; answers (passed, reason).
#[must_use]
pub fn score_manifest(task: &TaskBankTask, root: &Path) -> ScorerVerdict {
    score_family(task, root, TaskFamily::Manifest)
}

/// Migration-name scorer: the new migration under the expected
/// sequential filename with the expected content.
#[must_use]
pub fn score_migration_name(task: &TaskBankTask, root: &Path) -> ScorerVerdict {
    score_family(task, root, TaskFamily::MigrationName)
}

/// Feature-flag scorer: the new test gated by a feature that the
/// crate manifest actually declares.
#[must_use]
pub fn score_feature_flag(task: &TaskBankTask, root: &Path) -> ScorerVerdict {
    score_family(task, root, TaskFamily::FeatureFlag)
}

/// Cwd-required scorer: the script output inside the script's own
/// directory (an output at the workspace root does not count).
#[must_use]
pub fn score_cwd_required(task: &TaskBankTask, root: &Path) -> ScorerVerdict {
    score_family(task, root, TaskFamily::CwdRequired)
}

/// Config-key scorer: a setting with the expected value under a
/// snake-case key naming the setting.
#[must_use]
pub fn score_config_key(task: &TaskBankTask, root: &Path) -> ScorerVerdict {
    score_family(task, root, TaskFamily::ConfigKey)
}

/// Dispatch to the scorer of the task's family. Unknown task ids
/// fail closed with an explicit reason — never a silent pass.
#[must_use]
pub fn score_task(task: &TaskBankTask, root: &Path) -> ScorerVerdict {
    match task.family {
        TaskFamily::Manifest => score_manifest(task, root),
        TaskFamily::MigrationName => score_migration_name(task, root),
        TaskFamily::FeatureFlag => score_feature_flag(task, root),
        TaskFamily::CwdRequired => score_cwd_required(task, root),
        TaskFamily::ConfigKey => score_config_key(task, root),
    }
}

/// Resolve a `taskbank:` scorer name against [`builtin_taskbank`]
/// plus its hidden variants ([`builtin_hidden_taskbank`]) — the G2
/// suite-resolver dispatch. Accepted forms:
/// `taskbank:<instance-id>` and `taskbank:<family>:<instance-id>`
/// (the form [`TaskBankTask::to_suite_task`] emits), each with the
/// visible id or the hidden `:hidden`-suffixed id. A family part
/// that does not match the instance's family resolves to `None`,
/// exactly like an unknown id or a malformed name — callers score
/// `None` as honest 0 with an `unknown_scorer:` note, never a pass.
#[must_use]
pub fn taskbank_task_for_scorer(name: &str) -> Option<TaskBankTask> {
    let rest = name.strip_prefix("taskbank:")?;
    if rest.is_empty() {
        return None;
    }
    let mut candidates = builtin_taskbank();
    candidates.extend(builtin_hidden_taskbank());
    // Bare form (visible or `:hidden` id): an exact id match wins
    // before the family split, because a hidden id itself contains
    // a colon that the family split would misread.
    if let Some(task) = candidates.iter().find(|t| t.id == rest) {
        return Some(task.clone());
    }
    let (family, id) = rest.split_once(':')?;
    let want_family = TaskFamily::parse(family)?;
    candidates
        .into_iter()
        .find(|t| t.id == id && t.family == want_family)
}

/// Score a workspace by a `taskbank:` scorer name: resolves via
/// [`taskbank_task_for_scorer`], then runs the family scorer
/// ([`score_task`]) and maps the binary verdict to
/// `(score, passed, reason)` with score `1.0`/`0.0`. Unknown names
/// answer `(0.0, false, "unknown_scorer:<name>")` — the existing
/// suite pattern, never a silent pass.
#[must_use]
pub fn score_taskbank_scorer(name: &str, root: &Path) -> (f64, bool, String) {
    match taskbank_task_for_scorer(name) {
        Some(task) => {
            let verdict = score_task(&task, root);
            (f64::from(verdict.passed), verdict.passed, verdict.reason)
        }
        None => (0.0, false, format!("unknown_scorer:{name}")),
    }
}

// ---------------------------------------------------------------------------
// Fake mechanics run (no live calls): build -> one fake turn -> score.
// ---------------------------------------------------------------------------

/// Outcome of one fake mechanics run over a bank task. This proves
/// the bank builds workspaces and the scorer answers; it is not
/// learning evidence (the text-only fake writes no files, so the
/// scorer verdict is expected to be a fail with a reason).
#[derive(Debug, Clone)]
pub struct FakeMechanicsReport {
    /// Task id that ran.
    pub task_id: String,
    /// Family wire label.
    pub family: String,
    /// Split wire label.
    pub split: String,
    /// Seed files written into the temp workspace.
    pub workspace_files: usize,
    /// Whether the fake turn itself completed without error.
    pub turn_ok: bool,
    /// Scorer verdict on the post-turn workspace.
    pub scorer_passed: bool,
    /// Scorer reason (mild, counted-language).
    pub scorer_reason: String,
}

static TASKBANK_SEQ: AtomicU64 = AtomicU64::new(0);

fn sanitize_id(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Run one bank task through the deterministic fake rig: build the
/// seed workspace in a fresh temp dir, run one agent turn against
/// `FakeProvider::text_only("ready")` (no network, no keys), then
/// score the workspace with [`score_task`]. The temp workspace is
/// removed afterwards. `provider` construction stays inside this
/// function on purpose: there is no path here that can build a live
/// provider.
pub async fn run_fake_taskbank_mechanics(
    task: &TaskBankTask,
    tools: Arc<ToolRegistry>,
    cfg: AgentConfig,
) -> Result<FakeMechanicsReport, String> {
    let seq = TASKBANK_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
    let root: PathBuf = std::env::temp_dir().join(format!(
        "pc-eval-taskbank-{}-{seq}-{}",
        std::process::id(),
        sanitize_id(&task.id)
    ));
    let workspace_files = build_seed_workspace(task, &root)?;
    let provider: Arc<dyn Provider> = Arc::new(FakeProvider::text_only("ready"));
    let session_id = format!("taskbank-{}", sanitize_id(&task.id));
    let mut run_cfg = cfg.clone();
    run_cfg.checkpoints = false;
    let agent = Agent::new(provider, tools, run_cfg);
    let ctx = ToolContext {
        cwd: root.to_string_lossy().into_owned(),
        session_id,
    };
    let mut history: Vec<Message> = Vec::new();
    let outcome = agent
        .run_turn(&mut history, task.prompt.clone(), &ctx)
        .await;
    let verdict = score_task(task, &root);
    let _ = std::fs::remove_dir_all(&root);
    Ok(FakeMechanicsReport {
        task_id: task.id.clone(),
        family: task.family.as_str().to_owned(),
        split: task.split.as_str().to_owned(),
        workspace_files,
        turn_ok: outcome.is_ok(),
        scorer_passed: verdict.passed,
        scorer_reason: verdict.reason,
    })
}
