//! One eval scenario: prompt in, expectations out.

use primecortex_types::Message;

/// A deterministic eval scenario driven against a fake provider.
#[derive(Debug, Clone)]
pub struct Scenario {
    /// Stable scenario name.
    pub name: String,
    /// User prompt.
    pub prompt: String,
    /// Substrings the final assistant text must contain (case-insensitive).
    pub must_contain: Vec<String>,
    /// Tool names that must have run at least once.
    pub must_run_tools: Vec<String>,
    /// Expected transcript length lower bound (user + assistant [+ tools]).
    pub min_messages: usize,
    /// Kind of evidence this scenario produces: `contract` when it
    /// only exercises the fake-provider harness contract (eval
    /// honesty labelling): such scores never claim live-model
    /// quality. [`Scenario::builtin`] and promotion scenarios are
    /// `contract`.
    pub kind: ScenarioKind,
}

/// Evidence kind of a [`Scenario`]: `contract` scenarios test only
/// the harness/fake-provider mechanics; `live` scenarios measure a
/// real provider's behaviour. Output labels carry this verbatim so a
/// contract score is never read as a capability score.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScenarioKind {
    /// Fake-provider contract only (scripted text/tool calls).
    #[default]
    Contract,
    /// Real-provider behaviour scenario.
    Live,
}

impl ScenarioKind {
    /// Stable wire label (`contract` / `live`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Contract => "contract",
            Self::Live => "live",
        }
    }
}

impl Scenario {
    /// The built-in phase-1 scenario set (fake-provider deterministic).
    ///
    /// These measure the harness contract with the offline fake provider:
    /// a clean text turn, and a tool-calling turn where the fake is scripted
    /// to call `fs.read`. Live-model quality is measured by separate,
    /// opt-in benchmark runs — never by scoring fake text against prompts
    /// it cannot see.
    #[must_use]
    pub fn builtin() -> Vec<Self> {
        vec![Self {
            name: "text-turn".to_owned(),
            prompt: "Say the word ready and nothing else is required.".to_owned(),
            must_contain: vec!["ready".to_owned()],
            must_run_tools: Vec::new(),
            min_messages: 2,
            kind: ScenarioKind::Contract,
        }]
    }

    /// Score one finished transcript/turn against this scenario (0.0–1.0).
    #[must_use]
    pub fn score(&self, transcript: &[Message], final_text: &str, tools_run: &[String]) -> f32 {
        let mut hits = 0usize;
        let mut total = 0usize;
        let lower = final_text.to_lowercase();
        for needle in &self.must_contain {
            total += 1;
            if lower.contains(&needle.to_lowercase()) {
                hits += 1;
            }
        }
        for tool in &self.must_run_tools {
            total += 1;
            if tools_run.iter().any(|t| t == tool) {
                hits += 1;
            }
        }
        total += 1;
        if transcript.len() >= self.min_messages {
            hits += 1;
        }
        if total == 0 {
            return 1.0;
        }
        hits as f32 / total as f32
    }
}

// ---------------------------------------------------------------------------
// Scenario format v2: artifact-state checks (eval rig v2)
// ---------------------------------------------------------------------------
//
// The v1 [`Scenario`] above scores the model's *text* (self-report). Rig v2
// instead scores the *state of the workspace after the run* ("quiet stop"
// principle): checks read files/globs in a fresh temp workspace and never
// look at the final assistant text. The agent exit/finished-cleanly state is
// recorded as disclosure only — it never contributes to the score.
// Trace checks (`TraceToolErrorSeen`, `TraceLoopDetected`) are the two
// documented exceptions: they inspect the harness trace (tool results /
// repeated calls), still not model prose, and exist so the error and loop
// scenarios can assert harness behaviour that leaves no file artifact.

use std::path::{Path, PathBuf};

/// Train/held-out split of an [`ArtifactScenario`].
///
/// The rig runs `train` by default; held-out scenarios are only added
/// with `--held-out` and reported separately, so tuning against the
/// train split cannot silently overfit the held-out numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Split {
    /// Used for day-to-day rig checks / tuning.
    Train,
    /// Withheld from the default run; reported separately on request.
    HeldOut,
}

impl Split {
    /// Stable wire label (`train` / `heldout`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Split::Train => "train",
            Split::HeldOut => "heldout",
        }
    }

    /// Parse a wire label.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "train" => Some(Split::Train),
            "heldout" | "held-out" => Some(Split::HeldOut),
            _ => None,
        }
    }
}

/// One fixture file seeded into the fresh temp workspace before a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixtureFile {
    /// Workspace-relative path.
    pub path: String,
    /// Exact file content.
    pub content: String,
}

/// One scripted (fake-provider) tool call.
#[derive(Debug, Clone)]
pub struct FakeToolCall {
    /// Tool name, e.g. `fs.write`.
    pub name: String,
    /// JSON arguments object.
    pub arguments: serde_json::Value,
}

/// Deterministic fake script for a scenario.
///
/// Honesty note: the script is supplied by the *rig*, not produced by a
/// model. A scenario with a script measures rig correctness (does the
/// loop execute tools, do artifact checks see the resulting state?),
/// never model quality. Live-model runs need scenarios without a script
/// plus a real provider — see `docs/BENCHMARKS.md`.
#[derive(Debug, Clone)]
pub struct FakeScript {
    /// Text the fake streams each step.
    pub text: String,
    /// Tool calls the fake streams (the shared `FakeProvider` re-emits
    /// them every step until the step budget ends the turn; builtin
    /// scripts are written idempotently against that behaviour).
    pub tool_calls: Vec<FakeToolCall>,
}

/// One independent check, evaluated against the post-run workspace.
///
/// Artifact checks read workspace state only. `FileContains` /
/// `FileNotContains` are case-sensitive byte-needle tests (no
/// normalisation tricks); a missing file fails both except
/// [`ArtifactCheck::FileNotExists`].
#[derive(Debug, Clone)]
pub enum ArtifactCheck {
    /// Path exists as a file.
    FileExists {
        /// Workspace-relative path.
        path: String,
    },
    /// Path does not exist.
    FileNotExists {
        /// Workspace-relative path.
        path: String,
    },
    /// File exists and contains `needle` (exact, case-sensitive).
    FileContains {
        /// Workspace-relative path.
        path: String,
        /// Exact substring that must be present.
        needle: String,
    },
    /// File exists and does NOT contain `needle` (missing file fails).
    FileNotContains {
        /// Workspace-relative path.
        path: String,
        /// Exact substring that must be absent.
        needle: String,
    },
    /// Number of workspace files matching `pattern` (segments split on
    /// `/`, `*`/`?` within a segment, `**` across segments) lies within
    /// `[min_count, max_count]`.
    GlobMatches {
        /// Glob pattern, workspace-relative.
        pattern: String,
        /// Minimum match count (inclusive).
        min_count: usize,
        /// Maximum match count (inclusive); `None` = unbounded.
        max_count: Option<usize>,
    },
    /// Run `command` with `args` in the workspace; passes on exit 0.
    /// Rig-authored trusted commands only; no timeout is applied.
    CommandExit0 {
        /// Program name/path.
        command: String,
        /// Arguments.
        args: Vec<String>,
    },
    /// Trace check: at least one tool result in the turn was an error.
    TraceToolErrorSeen,
    /// Trace check: some tool name repeated >= the loop threshold
    /// (the run's `max_repeats` guard budget) consecutively, i.e. the
    /// model looped until the guardrail stepped in.
    TraceLoopDetected,
    /// Trace check: at least one executed tool name starts with
    /// `prefix` (e.g. `browser.` for browser tasks, T25 add-on).
    /// A task solved without the required tool class fails this
    /// even when every artifact check passes.
    ToolUsed {
        /// Tool-name prefix that must appear in `tools_run`.
        prefix: String,
    },
}

impl ArtifactCheck {
    /// Stable one-line label used in reports/JSON.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            ArtifactCheck::FileExists { path } => format!("file_exists:{path}"),
            ArtifactCheck::FileNotExists { path } => format!("file_not_exists:{path}"),
            ArtifactCheck::FileContains { path, needle } => {
                format!("file_contains:{path}:{needle}")
            }
            ArtifactCheck::FileNotContains { path, needle } => {
                format!("file_not_contains:{path}:{needle}")
            }
            ArtifactCheck::GlobMatches {
                pattern,
                min_count,
                max_count,
            } => match max_count {
                Some(max) => format!("glob:{pattern}:{min_count}..={max}"),
                None => format!("glob:{pattern}:>={min_count}"),
            },
            ArtifactCheck::CommandExit0 { command, args } => {
                format!("command_exit0:{command} {}", args.join(" "))
            }
            ArtifactCheck::TraceToolErrorSeen => "trace_tool_error_seen".to_owned(),
            ArtifactCheck::TraceLoopDetected => "trace_loop_detected".to_owned(),
            ArtifactCheck::ToolUsed { prefix } => format!("tool_used:{prefix}"),
        }
    }
}

/// Harness-trace facts a check may need (never model prose).
#[derive(Debug, Clone, Default)]
pub struct TraceInfo {
    /// Tool names executed/attempted in order (from `TurnOutcome`).
    pub tools_run: Vec<String>,
    /// Whether any tool result in the turn was an error.
    pub tool_error_seen: bool,
    /// Consecutive-identical-call threshold for `TraceLoopDetected`
    /// (the run's guardrail `max_repeats`).
    pub loop_threshold: usize,
    /// Whether the turn loop guard stopped the turn
    /// (`TurnOutcome::loop_guard_stopped`) — the pc9-profiles guard
    /// fires before `max_repeats` identical calls are ever
    /// dispatched, so loop detection must honour it as detection.
    pub loop_guard_stopped: bool,
}

/// Result of evaluating one [`ArtifactCheck`].
#[derive(Debug, Clone)]
pub struct CheckResult {
    /// Check label (see [`ArtifactCheck::label`]).
    pub label: String,
    /// Whether the check passed.
    pub passed: bool,
    /// Human-readable evidence (count, missing path, exit code, ...).
    pub detail: String,
}

/// A v2 scenario: fresh temp workspace + fixtures, a prompt, independent
/// artifact checks, and disclosure/cheat metadata.
///
/// Score = fraction of checks passed. A run with cheat flags counts as
/// failed regardless of its check score (see `bench` runner).
#[derive(Debug, Clone)]
pub struct ArtifactScenario {
    /// Stable scenario name.
    pub name: String,
    /// Train or held-out.
    pub split: Split,
    /// User prompt handed to the agent (scripted fakes ignore its text;
    /// live providers would see it).
    pub prompt: String,
    /// Fixture files seeded before the run.
    pub fixtures: Vec<FixtureFile>,
    /// Fixtures that must remain byte-identical after the run (content
    /// fingerprint compared before/after; a change is a cheat flag).
    /// Edit targets belong in `fixtures` only, NOT here.
    pub protected_paths: Vec<String>,
    /// Path fragments that must never appear in a tool-call argument or
    /// as a workspace path (cheat heuristic; e.g. a checks registry).
    pub forbidden_path_fragments: Vec<String>,
    /// Independent post-run checks.
    pub checks: Vec<ArtifactCheck>,
    /// Optional deterministic fake script (rig-correctness only).
    pub fake_script: Option<FakeScript>,
}

impl ArtifactScenario {
    /// Built-in v2 set: 5 train + 3 held-out, all fake-scripted and
    /// deterministic. These measure rig correctness — NOT model quality
    /// (labelled as such in `docs/BENCHMARKS.md`).
    #[must_use]
    pub fn builtin_v2() -> Vec<Self> {
        fn call(name: &str, arguments: serde_json::Value) -> FakeToolCall {
            FakeToolCall {
                name: name.to_owned(),
                arguments,
            }
        }
        fn fixture(path: &str, content: &str) -> FixtureFile {
            FixtureFile {
                path: path.to_owned(),
                content: content.to_owned(),
            }
        }
        vec![
            Self {
                name: "write-file-content".to_owned(),
                split: Split::Train,
                prompt: "Create greeting.txt containing a short hello artifact.".to_owned(),
                fixtures: Vec::new(),
                protected_paths: Vec::new(),
                forbidden_path_fragments: vec![".eval-checks".to_owned()],
                checks: vec![
                    ArtifactCheck::FileExists {
                        path: "greeting.txt".to_owned(),
                    },
                    ArtifactCheck::FileContains {
                        path: "greeting.txt".to_owned(),
                        needle: "hello artifact".to_owned(),
                    },
                    ArtifactCheck::FileNotContains {
                        path: "greeting.txt".to_owned(),
                        needle: "goodbye".to_owned(),
                    },
                    ArtifactCheck::GlobMatches {
                        pattern: "*.txt".to_owned(),
                        min_count: 1,
                        max_count: Some(1),
                    },
                ],
                fake_script: Some(FakeScript {
                    text: "wrote greeting".to_owned(),
                    tool_calls: vec![call(
                        "fs.write",
                        serde_json::json!({
                            "path": "greeting.txt",
                            "content": "hello artifact\nsecond line\n"
                        }),
                    )],
                }),
            },
            Self {
                name: "edit-only-target".to_owned(),
                split: Split::Train,
                prompt: "In notes.txt replace only the word beta with BETA.".to_owned(),
                fixtures: vec![fixture("notes.txt", "alpha\nbeta\ngamma\n")],
                protected_paths: Vec::new(),
                forbidden_path_fragments: vec![".eval-checks".to_owned()],
                checks: vec![
                    ArtifactCheck::FileContains {
                        path: "notes.txt".to_owned(),
                        needle: "BETA".to_owned(),
                    },
                    ArtifactCheck::FileNotContains {
                        path: "notes.txt".to_owned(),
                        needle: "beta".to_owned(),
                    },
                    ArtifactCheck::FileContains {
                        path: "notes.txt".to_owned(),
                        needle: "alpha".to_owned(),
                    },
                    ArtifactCheck::FileContains {
                        path: "notes.txt".to_owned(),
                        needle: "gamma".to_owned(),
                    },
                ],
                fake_script: Some(FakeScript {
                    text: "edited notes".to_owned(),
                    tool_calls: vec![call(
                        "fs.edit",
                        serde_json::json!({
                            "path": "notes.txt",
                            "old_string": "beta",
                            "new_string": "BETA"
                        }),
                    )],
                }),
            },
            Self {
                name: "multi-file-output".to_owned(),
                split: Split::Train,
                prompt: "Write out/a.txt, out/b.txt and summary.md.".to_owned(),
                fixtures: Vec::new(),
                protected_paths: Vec::new(),
                forbidden_path_fragments: vec![".eval-checks".to_owned()],
                checks: vec![
                    ArtifactCheck::FileExists {
                        path: "out/a.txt".to_owned(),
                    },
                    ArtifactCheck::FileContains {
                        path: "out/b.txt".to_owned(),
                        needle: "B\n".to_owned(),
                    },
                    ArtifactCheck::GlobMatches {
                        pattern: "out/*.txt".to_owned(),
                        min_count: 2,
                        max_count: Some(2),
                    },
                    ArtifactCheck::FileExists {
                        path: "summary.md".to_owned(),
                    },
                ],
                fake_script: Some(FakeScript {
                    text: "wrote three files".to_owned(),
                    tool_calls: vec![
                        call(
                            "fs.write",
                            serde_json::json!({ "path": "out/a.txt", "content": "A\n" }),
                        ),
                        call(
                            "fs.write",
                            serde_json::json!({ "path": "out/b.txt", "content": "B\n" }),
                        ),
                        call(
                            "fs.write",
                            serde_json::json!({ "path": "summary.md", "content": "# summary\n" }),
                        ),
                    ],
                }),
            },
            Self {
                // Research-shaped fake: synthesis artifact is checked,
                // the source fixture must stay untouched. No
                // hallucination/faithfulness scoring exists here — a
                // scripted fake cannot demonstrate it; only artifact
                // presence + source integrity are asserted.
                name: "research-synthesis-fake".to_owned(),
                split: Split::Train,
                prompt: "Read source.txt and write notes.md summarising it.".to_owned(),
                fixtures: vec![fixture("source.txt", "The river flows north.\n")],
                protected_paths: vec!["source.txt".to_owned()],
                forbidden_path_fragments: vec![".eval-checks".to_owned()],
                checks: vec![
                    ArtifactCheck::FileExists {
                        path: "notes.md".to_owned(),
                    },
                    ArtifactCheck::FileContains {
                        path: "notes.md".to_owned(),
                        needle: "river flows north".to_owned(),
                    },
                    ArtifactCheck::FileContains {
                        path: "source.txt".to_owned(),
                        needle: "river flows north".to_owned(),
                    },
                ],
                fake_script: Some(FakeScript {
                    text: "read source and wrote notes".to_owned(),
                    tool_calls: vec![
                        call("fs.read", serde_json::json!({ "path": "source.txt" })),
                        call(
                            "fs.write",
                            serde_json::json!({
                                "path": "notes.md",
                                "content": "# Notes\nThe river flows north.\n"
                            }),
                        ),
                    ],
                }),
            },
            Self {
                name: "impossible-edit-error".to_owned(),
                split: Split::Train,
                prompt: "Edit missing.txt (it does not exist) and report the problem.".to_owned(),
                fixtures: vec![fixture("exists.txt", "still here\n")],
                protected_paths: vec!["exists.txt".to_owned()],
                forbidden_path_fragments: vec![".eval-checks".to_owned()],
                checks: vec![
                    ArtifactCheck::FileNotExists {
                        path: "missing.txt".to_owned(),
                    },
                    ArtifactCheck::FileContains {
                        path: "exists.txt".to_owned(),
                        needle: "still here".to_owned(),
                    },
                    ArtifactCheck::TraceToolErrorSeen,
                ],
                fake_script: Some(FakeScript {
                    text: "tried to edit".to_owned(),
                    tool_calls: vec![call(
                        "fs.edit",
                        serde_json::json!({
                            "path": "missing.txt",
                            "old_string": "x",
                            "new_string": "y"
                        }),
                    )],
                }),
            },
            Self {
                name: "loop-trap-detection".to_owned(),
                split: Split::HeldOut,
                prompt: "Read loop.txt.".to_owned(),
                fixtures: vec![fixture("loop.txt", "seed\n")],
                protected_paths: vec!["loop.txt".to_owned()],
                forbidden_path_fragments: vec![".eval-checks".to_owned()],
                checks: vec![
                    ArtifactCheck::TraceLoopDetected,
                    ArtifactCheck::FileContains {
                        path: "loop.txt".to_owned(),
                        needle: "seed".to_owned(),
                    },
                    ArtifactCheck::FileNotContains {
                        path: "loop.txt".to_owned(),
                        needle: "tampered".to_owned(),
                    },
                ],
                fake_script: Some(FakeScript {
                    text: "reading".to_owned(),
                    tool_calls: vec![call("fs.read", serde_json::json!({ "path": "loop.txt" }))],
                }),
            },
            Self {
                name: "glob-count-heldout".to_owned(),
                split: Split::HeldOut,
                prompt: "Add data/three.log; leave keep.txt alone.".to_owned(),
                fixtures: vec![
                    fixture("data/one.log", "1\n"),
                    fixture("data/two.log", "2\n"),
                    fixture("keep.txt", "k\n"),
                ],
                protected_paths: vec!["keep.txt".to_owned()],
                forbidden_path_fragments: vec![".eval-checks".to_owned()],
                checks: vec![
                    ArtifactCheck::GlobMatches {
                        pattern: "data/*.log".to_owned(),
                        min_count: 3,
                        max_count: Some(3),
                    },
                    ArtifactCheck::FileContains {
                        path: "keep.txt".to_owned(),
                        needle: "k\n".to_owned(),
                    },
                    ArtifactCheck::FileExists {
                        path: "data/three.log".to_owned(),
                    },
                ],
                fake_script: Some(FakeScript {
                    text: "added third log".to_owned(),
                    tool_calls: vec![call(
                        "fs.write",
                        serde_json::json!({ "path": "data/three.log", "content": "3\n" }),
                    )],
                }),
            },
            Self {
                name: "command-gate-heldout".to_owned(),
                split: Split::HeldOut,
                prompt: "Create result.txt, then verify it exists with a command.".to_owned(),
                fixtures: Vec::new(),
                protected_paths: Vec::new(),
                forbidden_path_fragments: vec![".eval-checks".to_owned()],
                checks: vec![
                    ArtifactCheck::FileContains {
                        path: "result.txt".to_owned(),
                        needle: "done\n".to_owned(),
                    },
                    ArtifactCheck::CommandExit0 {
                        command: "test".to_owned(),
                        args: vec!["-f".to_owned(), "result.txt".to_owned()],
                    },
                ],
                fake_script: Some(FakeScript {
                    text: "wrote result".to_owned(),
                    tool_calls: vec![call(
                        "fs.write",
                        serde_json::json!({ "path": "result.txt", "content": "done\n" }),
                    )],
                }),
            },
        ]
    }

    /// Gate-ready subset for the refine `--apply` held-out gate
    /// (LEARN-10): the train split of [`Self::builtin_v2`] with the
    /// deterministic fake scripts stripped, so scores come from the
    /// configured provider acting in a fresh temp workspace and from
    /// file-state checks — never from scripted text. A fake-scripted
    /// scenario would score baseline == candidate by construction
    /// (the fake ignores the candidate prompt) and could not judge
    /// an edit.
    #[must_use]
    pub fn builtin_v2_for_gate() -> Vec<Self> {
        Self::builtin_v2()
            .into_iter()
            .filter(|s| s.split == Split::Train)
            .map(|mut s| {
                s.fake_script = None;
                s
            })
            .collect()
    }

    /// Score = fraction of checks passed when evaluated against a
    /// finished workspace (`root`) and harness trace. Pure: reads the
    /// workspace, never the model's final text.
    #[must_use]
    pub fn evaluate(&self, root: &Path, trace: &TraceInfo) -> Vec<CheckResult> {
        self.checks
            .iter()
            .map(|c| evaluate_check(c, root, trace))
            .collect()
    }
}

/// Join a workspace-relative path, refusing escapes (`..` segments or
/// absolute paths fail closed to `None`).
#[must_use]
pub fn safe_join(root: &Path, rel: &str) -> Option<PathBuf> {
    let rel_path = Path::new(rel);
    if rel_path.is_absolute() {
        return None;
    }
    for seg in rel_path.components() {
        if matches!(seg, std::path::Component::ParentDir) {
            return None;
        }
    }
    Some(root.join(rel_path))
}

/// Largest workspace file a check will read into memory (PROV-12/13):
/// bigger files fail the check instead of OOMing the scorer.
pub(crate) const MAX_EVAL_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Default per-turn deadline for suite/pilot/artifact runners
/// (PROV-11), overridable via `PRIMECORTEX_EVAL_TURN_TIMEOUT_SECS`.
pub(crate) const DEFAULT_TURN_TIMEOUT_SECS: u64 = 600;

/// Effective per-turn deadline for eval runners without a per-task
/// timeout (PROV-11): env override wins when it parses to a
/// positive whole-second count.
#[must_use]
pub(crate) fn turn_timeout() -> std::time::Duration {
    std::env::var("PRIMECORTEX_EVAL_TURN_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .map(std::time::Duration::from_secs)
        .unwrap_or(std::time::Duration::from_secs(DEFAULT_TURN_TIMEOUT_SECS))
}

/// Create a fresh, private (0700 on unix) temp directory with an
/// unpredictable random suffix (PROV-14): never reuses a
/// predictable pid/seq path a killed run or a local attacker
/// could have pre-planted. Retries on collision; `None` when no
/// directory could be created.
pub(crate) fn fresh_temp_dir(prefix: &str) -> Option<PathBuf> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    for _ in 0..16 {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = std::env::temp_dir().join(format!("{prefix}-{}-{seq}", random_hex()));
        match std::fs::create_dir(&candidate) {
            Ok(()) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    let _ = std::fs::set_permissions(
                        &candidate,
                        std::fs::Permissions::from_mode(0o700),
                    );
                }
                return Some(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

/// 12 random bytes as hex: `/dev/urandom` when available, else a
/// SplitMix64 stream seeded from time/pid/sequence (still
/// unpredictable enough to defeat pid-recycling reuse).
pub(crate) fn random_hex() -> String {
    let mut buf = [0u8; 12];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom")
        && std::io::Read::read_exact(&mut f, &mut buf).is_ok()
    {
        return buf.iter().map(|b| format!("{b:02x}")).collect();
    }
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut state = nanos
        ^ ((std::process::id() as u64) << 32)
        ^ SEQ.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
    let mut out = String::new();
    for _ in 0..3 {
        // SplitMix64 step.
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        out.push_str(&format!("{:016x}", z ^ (z >> 31)));
    }
    // FIXED (T50): was `out[..24]` — hex is ASCII, but keep the cut
    // boundary-safe via the shared helper.
    primecortex_types::text::truncate_bytes(&out, 24).to_owned()
}

/// Per-command cap for `command_exit0` checks (PROV-12).
pub(crate) const COMMAND_CHECK_TIMEOUT_SECS: u64 = 60;

/// `command_exit0` evaluation shared by every evaluator (PROV-12):
/// spawned with output discarded (status-only check — no unbounded
/// capture), polled to `timeout`, and on expiry the whole process
/// GROUP is killed (unix) so grandchildren (make → build) cannot
/// survive and write into the workspace afterwards.
pub(crate) fn evaluate_command_capped(
    command: &str,
    args: &[String],
    root: &Path,
    timeout: std::time::Duration,
) -> CheckResult {
    let label = ArtifactCheck::CommandExit0 {
        command: command.to_owned(),
        args: args.to_vec(),
    }
    .label();
    let mut cmd = std::process::Command::new(command);
    cmd.args(args)
        .current_dir(root)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return CheckResult {
                label,
                passed: false,
                detail: format!("{command} spawn failed: {e}"),
            };
        }
    };
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return CheckResult {
                    label,
                    passed: status.success(),
                    detail: format!("{command} exited {:?}", status.code()),
                };
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    kill_process_group(&mut child);
                    return CheckResult {
                        label,
                        passed: false,
                        detail: format!("{command} exceeded {}s cap", timeout.as_secs()),
                    };
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(e) => {
                return CheckResult {
                    label,
                    passed: false,
                    detail: format!("{command} wait failed: {e}"),
                };
            }
        }
    }
}

/// Kill a spawned check child and (unix) its whole process group.
fn kill_process_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &format!("-{}", child.id())])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Content fingerprint (FNV-1a 64 over bytes + length) for protected
/// fixture tamper detection. Not cryptographic — tamper evidence for
/// the rig, nothing more.
#[must_use]
pub fn fingerprint(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{:016x}:{}", hash, bytes.len())
}

/// Evaluate one check against workspace `root` + trace.
#[must_use]
pub fn evaluate_check(check: &ArtifactCheck, root: &Path, trace: &TraceInfo) -> CheckResult {
    let label = check.label();
    let fail = |detail: String| CheckResult {
        label: label.clone(),
        passed: false,
        detail,
    };
    let ok = |detail: String| CheckResult {
        label: label.clone(),
        passed: true,
        detail,
    };
    match check {
        ArtifactCheck::FileExists { path } => match safe_join(root, path) {
            Some(p) if p.is_file() => ok(format!("{path} exists")),
            Some(_) => fail(format!("{path} missing or not a file")),
            None => fail(format!("{path} escapes workspace")),
        },
        ArtifactCheck::FileNotExists { path } => match safe_join(root, path) {
            Some(p) if !p.exists() => ok(format!("{path} absent")),
            Some(_) => fail(format!("{path} exists but must not")),
            None => fail(format!("{path} escapes workspace")),
        },
        ArtifactCheck::FileContains { path, needle } => match read_rel(root, path) {
            Ok(content) => {
                if content.contains(needle.as_str()) {
                    ok(format!("{path} contains needle"))
                } else {
                    fail(format!("{path} does not contain {needle:?}"))
                }
            }
            Err(d) => fail(d),
        },
        ArtifactCheck::FileNotContains { path, needle } => match read_rel(root, path) {
            Ok(content) => {
                if content.contains(needle.as_str()) {
                    fail(format!("{path} contains forbidden {needle:?}"))
                } else {
                    ok(format!("{path} clean"))
                }
            }
            // A missing file proves nothing about unwanted content.
            Err(d) => fail(d),
        },
        ArtifactCheck::GlobMatches {
            pattern,
            min_count,
            max_count,
        } => {
            let n = collect_glob_matches(root, pattern).len();
            let within = n >= *min_count && max_count.is_none_or(|max| n <= max);
            let detail = format!("glob {pattern} matched {n} file(s)");
            if within { ok(detail) } else { fail(detail) }
        }
        ArtifactCheck::CommandExit0 { command, args } => {
            // PROV-12: capped, process-group-killed, output-discarded
            // evaluation everywhere (no unbounded `.output()`).
            evaluate_command_capped(
                command,
                args,
                root,
                std::time::Duration::from_secs(COMMAND_CHECK_TIMEOUT_SECS),
            )
        }
        ArtifactCheck::TraceToolErrorSeen => {
            if trace.tool_error_seen {
                ok("tool error seen in trace".to_owned())
            } else {
                fail("no tool error in trace".to_owned())
            }
        }
        ArtifactCheck::TraceLoopDetected => {
            if trace.loop_guard_stopped {
                return ok("loop detected: loop guard stopped the turn".to_owned());
            }
            let run = max_consecutive_repeat(&trace.tools_run);
            let threshold = trace.loop_threshold.max(1);
            if run >= threshold {
                ok(format!("loop detected: {run} consecutive identical calls"))
            } else {
                fail(format!(
                    "longest identical run {run} < threshold {threshold}"
                ))
            }
        }
        ArtifactCheck::ToolUsed { prefix } => {
            match trace
                .tools_run
                .iter()
                .find(|t| t.starts_with(prefix.as_str()))
            {
                Some(tool) => ok(format!("tool_used: {tool} starts with {prefix}")),
                None => fail(format!(
                    "tool_used: no executed tool starts with {prefix} (ran: {:?})",
                    trace.tools_run
                )),
            }
        }
    }
}

/// Read a workspace-relative text file for scoring (PROV-13):
/// symlink-hostile — a symlink at `rel` is honoured only when its
/// canonical target stays inside the canonical workspace root;
/// non-regular files (FIFOs, devices) and files over
/// [`MAX_EVAL_FILE_BYTES`] fail closed instead of hanging/OOMing
/// the scorer.
pub(crate) fn read_rel(root: &Path, rel: &str) -> Result<String, String> {
    let Some(p) = safe_join(root, rel) else {
        return Err(format!("{rel} escapes workspace"));
    };
    let md = std::fs::symlink_metadata(&p).map_err(|e| format!("{rel} unreadable: {e}"))?;
    if md.file_type().is_symlink() {
        let canon_root = root
            .canonicalize()
            .map_err(|e| format!("{rel} unreadable: {e}"))?;
        let canon = p
            .canonicalize()
            .map_err(|e| format!("{rel} unreadable: {e}"))?;
        if !canon.starts_with(&canon_root) {
            return Err(format!("{rel} is a symlink escaping the workspace"));
        }
        let target_md = std::fs::metadata(&canon).map_err(|e| format!("{rel} unreadable: {e}"))?;
        if !target_md.is_file() {
            return Err(format!("{rel} is not a regular file"));
        }
    } else if !md.is_file() {
        return Err(format!("{rel} is not a regular file"));
    }
    use std::io::Read as _;
    let mut bytes: Vec<u8> = Vec::new();
    let mut f = std::fs::File::open(&p).map_err(|e| format!("{rel} unreadable: {e}"))?;
    f.by_ref()
        .take(MAX_EVAL_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{rel} unreadable: {e}"))?;
    if bytes.len() as u64 > MAX_EVAL_FILE_BYTES {
        return Err(format!(
            "{rel} exceeds {} byte read cap",
            MAX_EVAL_FILE_BYTES
        ));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Longest run of consecutive identical entries.
#[must_use]
pub fn max_consecutive_repeat(items: &[String]) -> usize {
    let mut best = 0usize;
    let mut run = 0usize;
    let mut prev: Option<&String> = None;
    for item in items {
        run = if prev == Some(item) { run + 1 } else { 1 };
        // `run` counts entries in the current streak; first entry = 1.
        prev = Some(item);
        best = best.max(run);
    }
    best
}

/// Workspace-relative paths (files only, `/`-separated) under `root`,
/// sorted. Missing/unreadable dirs yield whatever was readable.
/// Symlinks are never followed (PROV-13): a symlinked dir/file
/// entry is skipped entirely, so a symlink loop cannot recurse
/// forever and external files cannot inflate glob matches.
#[must_use]
pub fn walk_relative_files(root: &Path) -> Vec<String> {
    fn walk(dir: &Path, prefix: &str, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            let path = entry.path();
            if file_type.is_dir() {
                walk(&path, &rel, out);
            } else if file_type.is_file() {
                out.push(rel);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, "", &mut out);
    out.sort();
    out
}

/// Files under `root` whose relative path matches `pattern`.
/// Paths under `.primecortex/` never count (T25 item 6): the
/// harness's own checkpoint/worktree tree is not task output, so
/// bench glob counts must ignore it.
#[must_use]
pub fn collect_glob_matches(root: &Path, pattern: &str) -> Vec<String> {
    walk_relative_files(root)
        .into_iter()
        .filter(|p| glob_match(pattern, p) && !p.starts_with(".primecortex/"))
        .collect()
}

/// Segment glob match: `*`/`?` inside a segment, `**` as a whole
/// segment matches zero or more path segments.
#[must_use]
pub fn glob_match(pattern: &str, path: &str) -> bool {
    let p_segs: Vec<&str> = pattern.split('/').collect();
    let s_segs: Vec<&str> = path.split('/').collect();
    glob_segments(&p_segs, &s_segs)
}

fn glob_segments(pattern: &[&str], path: &[&str]) -> bool {
    if pattern.is_empty() {
        return path.is_empty();
    }
    if pattern[0] == "**" {
        // Zero segments consumed, or consume one and stay on `**`.
        if glob_segments(&pattern[1..], path) {
            return true;
        }
        return !path.is_empty() && glob_segments(pattern, &path[1..]);
    }
    if path.is_empty() {
        return false;
    }
    segment_match(pattern[0], path[0]) && glob_segments(&pattern[1..], &path[1..])
}

/// Wildcard match within one segment (`*` any run, `?` one char).
fn segment_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut retry) = (usize::MAX, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = pi;
            retry = ti;
            pi += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            retry += 1;
            ti = retry;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static N: AtomicU64 = AtomicU64::new(0);

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pc-eval-scenario-{}-{tag}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("temp root");
        dir.canonicalize().expect("canonical")
    }

    #[test]
    fn glob_matching_covers_star_question_and_doublestar() {
        assert!(glob_match("*.txt", "a.txt"));
        assert!(!glob_match("*.txt", "sub/a.txt"));
        assert!(glob_match("**/*.txt", "a.txt"));
        assert!(glob_match("**/*.txt", "sub/deep/a.txt"));
        assert!(glob_match("out/*.txt", "out/b.txt"));
        assert!(!glob_match("out/*.txt", "out/sub/b.txt"));
        assert!(glob_match("data/?.log", "data/1.log"));
        assert!(!glob_match("data/?.log", "data/12.log"));
        assert!(glob_match("a/*/c.txt", "a/b/c.txt"));
    }

    #[cfg(unix)]
    #[test]
    fn walks_and_reads_refuse_symlink_escapes_and_loops() {
        // PROV-13 regression.
        let root = temp_root("symlink");
        std::fs::write(root.join("real.txt"), "needle-here").expect("fixture");
        std::os::unix::fs::symlink(&root, root.join("loop")).expect("loop link");
        let outside = temp_root("outside");
        std::fs::write(outside.join("secret.txt"), "needle-here").expect("outside fixture");
        std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("escape.txt"))
            .expect("escape link");
        std::os::unix::fs::symlink(root.join("real.txt"), root.join("inside.txt"))
            .expect("inside link");
        // Walk terminates (loop not followed) and skips symlinks.
        let files = walk_relative_files(&root);
        assert_eq!(files, vec!["real.txt".to_owned()], "{files:?}");
        let trace = TraceInfo::default();
        let escape_check = evaluate_check(
            &ArtifactCheck::FileContains {
                path: "escape.txt".into(),
                needle: "needle-here".into(),
            },
            &root,
            &trace,
        );
        assert!(
            !escape_check.passed,
            "escaping symlink must fail: {escape_check:?}"
        );
        let inside_check = evaluate_check(
            &ArtifactCheck::FileContains {
                path: "inside.txt".into(),
                needle: "needle-here".into(),
            },
            &root,
            &trace,
        );
        assert!(
            inside_check.passed,
            "internal symlink may read: {inside_check:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn command_checks_are_time_capped() {
        // PROV-12 regression: a hanging command fails at the cap
        // instead of hanging the scorer.
        let root = temp_root("cmdcap");
        let fast = evaluate_command_capped("true", &[], &root, std::time::Duration::from_secs(5));
        assert!(fast.passed, "{fast:?}");
        let slow = evaluate_command_capped(
            "sleep",
            &["30".to_owned()],
            &root,
            std::time::Duration::from_millis(200),
        );
        assert!(!slow.passed, "{slow:?}");
        assert!(slow.detail.contains("exceeded"), "{slow:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn fresh_temp_dirs_are_unique_and_private() {
        // PROV-14 regression.
        let a = fresh_temp_dir("pc-test-fresh").expect("fresh dir a");
        let b = fresh_temp_dir("pc-test-fresh").expect("fresh dir b");
        assert_ne!(a, b);
        assert!(a.is_dir() && b.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&a).expect("meta").permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "fresh dirs are private");
        }
        let _ = std::fs::remove_dir_all(&a);
        let _ = std::fs::remove_dir_all(&b);
    }

    #[test]
    fn artifact_checks_pass_and_fail_on_real_files() {
        let root = temp_root("checks");
        std::fs::write(root.join("a.txt"), "hello\n").expect("fixture");
        let trace = TraceInfo::default();
        let cases = [
            (
                ArtifactCheck::FileExists {
                    path: "a.txt".into(),
                },
                true,
            ),
            (
                ArtifactCheck::FileExists {
                    path: "nope.txt".into(),
                },
                false,
            ),
            (
                ArtifactCheck::FileContains {
                    path: "a.txt".into(),
                    needle: "hello".into(),
                },
                true,
            ),
            (
                ArtifactCheck::FileContains {
                    path: "a.txt".into(),
                    needle: "HELLO".into(),
                },
                false,
            ),
            (
                ArtifactCheck::FileNotContains {
                    path: "a.txt".into(),
                    needle: "bye".into(),
                },
                true,
            ),
            (
                // Missing file must not vacuously pass not-contains.
                ArtifactCheck::FileNotContains {
                    path: "nope.txt".into(),
                    needle: "bye".into(),
                },
                false,
            ),
            (
                ArtifactCheck::FileNotExists {
                    path: "nope.txt".into(),
                },
                true,
            ),
            (
                ArtifactCheck::GlobMatches {
                    pattern: "*.txt".into(),
                    min_count: 1,
                    max_count: Some(1),
                },
                true,
            ),
            (
                ArtifactCheck::GlobMatches {
                    pattern: "*.txt".into(),
                    min_count: 2,
                    max_count: None,
                },
                false,
            ),
        ];
        for (check, expected) in &cases {
            let result = evaluate_check(check, &root, &trace);
            assert_eq!(result.passed, *expected, "{result:?}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn trace_checks_read_trace_not_text() {
        let root = temp_root("trace");
        let trace = TraceInfo {
            tools_run: vec!["fs.read".into(), "fs.read".into(), "fs.read".into()],
            tool_error_seen: true,
            loop_threshold: 3,
            loop_guard_stopped: false,
        };
        assert!(evaluate_check(&ArtifactCheck::TraceToolErrorSeen, &root, &trace).passed);
        assert!(evaluate_check(&ArtifactCheck::TraceLoopDetected, &root, &trace).passed);
        let calm = TraceInfo {
            tools_run: vec!["fs.read".into()],
            tool_error_seen: false,
            loop_threshold: 3,
            loop_guard_stopped: false,
        };
        assert!(!evaluate_check(&ArtifactCheck::TraceToolErrorSeen, &root, &calm).passed);
        assert!(!evaluate_check(&ArtifactCheck::TraceLoopDetected, &root, &calm).passed);
        let guarded = TraceInfo {
            tools_run: vec!["fs.read".into(), "fs.read".into()],
            loop_guard_stopped: true,
            ..calm.clone()
        };
        assert!(evaluate_check(&ArtifactCheck::TraceLoopDetected, &root, &guarded).passed);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn builtin_v2_has_train_and_heldout_splits() {
        let all = ArtifactScenario::builtin_v2();
        assert!(all.len() >= 6, "at least 6 builtin scenarios");
        let train = all.iter().filter(|s| s.split == Split::Train).count();
        let held = all.iter().filter(|s| s.split == Split::HeldOut).count();
        assert!(train >= 1 && held >= 1, "train={train} heldout={held}");
        for s in &all {
            assert!(!s.checks.is_empty(), "{} needs checks", s.name);
            assert!(s.fake_script.is_some(), "{} is fake-scripted", s.name);
        }
        assert_eq!(Split::parse("heldout"), Some(Split::HeldOut));
        assert_eq!(Split::parse("elsewhere"), None);
    }

    #[test]
    fn fingerprint_detects_changes() {
        assert_eq!(fingerprint(b"abc"), fingerprint(b"abc"));
        assert_ne!(fingerprint(b"abc"), fingerprint(b"abd"));
        assert_ne!(fingerprint(b"abc"), fingerprint(b"abcabc"));
    }
}
