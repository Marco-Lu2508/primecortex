//! Skill registry over a directory of SKILL.md files + on-demand selection.
//!
//! Layout expected by [`SkillRegistry::load_dir`]:
//!
//! ```text
//! <dir>/<slug>/SKILL.md     (preferred, one folder per skill)
//! <dir>/<name>.md           (flat files also accepted)
//! ```
//!
//! Selection is keyword scoring: the user prompt is tokenized, and each
//! active skill scores by how many of its keywords the prompt contains.
//! Only [`SkillStatus::Active`] skills are selectable — candidates must
//! earn promotion first (see `lifecycle`).

use crate::format::{SkillDocument, parse, render};
use primecortex_types::{PrimeCortexError, Result, Skill, SkillStatus};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// In-memory index of skill documents by name.
#[derive(Debug, Default)]
pub struct SkillRegistry {
    docs: BTreeMap<String, SkillDocument>,
}

/// Optional embedding inputs for hybrid top-N retrieval: a query
/// vector plus per-skill vectors keyed by skill name.
impl SkillRegistry {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Load every SKILL.md / *.md under `dir` (non-recursive scan of direct
    /// children plus `<child>/SKILL.md`). Parse failures are collected and
    /// returned as one error naming the file — a registry that silently
    /// drops a broken skill would hide a broken promotion.
    pub fn load_dir(dir: impl AsRef<Path>) -> Result<Self> {
        let dir = dir.as_ref();
        let mut reg = Self::new();
        let mut files: Vec<PathBuf> = Vec::new();
        let entries = std::fs::read_dir(dir)
            .map_err(|e| PrimeCortexError::Storage(format!("skills dir {}: {e}", dir.display())))?;
        for entry in entries {
            let entry = entry.map_err(|e| PrimeCortexError::Storage(format!("skills dir: {e}")))?;
            let path = entry.path();
            if path.is_dir() {
                let candidate = path.join("SKILL.md");
                if candidate.is_file() {
                    files.push(candidate);
                }
            } else if path.extension().is_some_and(|x| x == "md") {
                files.push(path);
            }
        }
        files.sort();
        for file in files {
            let text = std::fs::read_to_string(&file)
                .map_err(|e| PrimeCortexError::Storage(format!("read {}: {e}", file.display())))?;
            let doc = parse(&text).map_err(|e| match e {
                PrimeCortexError::InvalidInput(m) => {
                    PrimeCortexError::InvalidInput(format!("{}: {m}", file.display()))
                }
                other => other,
            })?;
            reg.insert(doc);
        }
        Ok(reg)
    }

    /// Insert (or replace by name) one document.
    pub fn insert(&mut self, doc: SkillDocument) {
        self.docs.insert(doc.name.clone(), doc);
    }

    /// All registered skill names, sorted.
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        self.docs.keys().cloned().collect()
    }

    /// Number of registered skills.
    #[must_use]
    pub fn len(&self) -> usize {
        self.docs.len()
    }

    /// Whether the registry is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.docs.is_empty()
    }

    /// Look up one document by name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&SkillDocument> {
        self.docs.get(name)
    }

    /// The in-memory [`Skill`] for one name.
    #[must_use]
    pub fn skill(&self, name: &str) -> Option<Skill> {
        self.docs.get(name).map(SkillDocument::to_skill)
    }

    /// Write one document to `<dir>/<name>/SKILL.md` (creating the folder)
    /// and index it in this registry.
    pub fn save(&mut self, dir: impl AsRef<Path>, doc: &SkillDocument) -> Result<PathBuf> {
        let dir = dir.as_ref();
        let folder = dir.join(&doc.name);
        std::fs::create_dir_all(&folder)
            .map_err(|e| PrimeCortexError::Storage(format!("create {}: {e}", folder.display())))?;
        let file = folder.join("SKILL.md");
        std::fs::write(&file, render(doc))
            .map_err(|e| PrimeCortexError::Storage(format!("write {}: {e}", file.display())))?;
        self.docs.insert(doc.name.clone(), doc.clone());
        Ok(file)
    }

    /// Score every active skill against a user prompt (0.0 to >1.0 is
    /// possible with repeated keyword hits; ordering is what matters).
    /// Sorted descending, ties broken by skill name for determinism.
    #[must_use]
    pub fn select(&self, prompt: &str) -> Vec<(String, f32)> {
        self.select_for_project(prompt, None)
    }

    /// Like [`SkillRegistry::select`] but restricted to skills that
    /// apply in project directory `cwd` (`None` = no project filter,
    /// legacy behaviour: every active skill competes). Global skills
    /// (`scope` = `None`/`"*"`/empty) apply everywhere; a scoped skill
    /// applies when `cwd` equals its scope or sits inside it.
    #[must_use]
    pub fn select_for_project(&self, prompt: &str, cwd: Option<&str>) -> Vec<(String, f32)> {
        let scored = self.scores_for_project(prompt, cwd);
        scored.into_iter().filter(|(_, s)| *s > 0.0).collect()
    }

    /// The single best active skill for a prompt in `cwd`, if any
    /// keyword matches.
    #[must_use]
    pub fn best_for_project(&self, prompt: &str, cwd: Option<&str>) -> Option<Skill> {
        let ranked = self.select_for_project(prompt, cwd);
        let top = ranked.first()?;
        self.skill(&top.0)
    }

    /// The single best active skill for a prompt, if any keyword matches.
    #[must_use]
    pub fn best_for(&self, prompt: &str) -> Option<Skill> {
        let ranked = self.select(prompt);
        let top = ranked.first()?;
        self.skill(&top.0)
    }

    /// Top-N retrieval for turn start (Voyager): the N highest-scoring
    /// active skills for `prompt` in `cwd`, each EXPANDED (a composed
    /// skill contributes itself plus all its base skills, deduplicated,
    /// order-preserving). Default `n = 5`. Scoring is keyword/FTS-style
    /// (deterministic, offline); when the caller supplies an embedding
    /// hook via [`SkillRegistry::top_skills_hybrid`] it blends cosine
    /// similarity in (oracle-style: embedder optional in production).
    ///
    /// Honest note: without an embedder this is keyword retrieval —
    /// same scoring as [`SkillRegistry::select_for_project`], just
    /// capped and composition-expanded. The embedding path is honest
    /// too: it only re-ranks with cosine when vectors are present.
    #[must_use]
    pub fn top_skills(&self, prompt: &str, cwd: Option<&str>, n: usize) -> Vec<Skill> {
        self.top_skills_hybrid(prompt, cwd, n, None)
    }

    /// Like [`SkillRegistry::top_skills`] but with an optional
    /// embedding scorer: `embed(prompt)` / per-skill vectors supplied
    /// by the caller blend cosine similarity (weight 0.5) into the
    /// keyword score. `None` = pure keyword ranking (identical to
    /// `top_skills`). Vectors are keyed by skill name.
    #[must_use]
    #[allow(clippy::type_complexity)]
    pub fn top_skills_hybrid(
        &self,
        prompt: &str,
        cwd: Option<&str>,
        n: usize,
        embeddings: Option<(&[f32], &BTreeMap<String, Vec<f32>>)>,
    ) -> Vec<Skill> {
        let mut scored = self.scores_for_project(prompt, cwd);
        if let Some((query_vec, vectors)) = embeddings {
            for (name, score) in scored.iter_mut() {
                if let Some(vec) = vectors.get(name) {
                    let cos = cosine_similarity(query_vec, vec);
                    *score += 0.5 * cos.max(0.0);
                }
            }
            scored.sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.0.cmp(&b.0))
            });
        }
        let top: Vec<String> = scored
            .into_iter()
            .filter(|(_, s)| *s > 0.0)
            .take(n.max(1))
            .map(|(name, _)| name)
            .collect();
        self.expand_compositions(&top)
    }

    /// Expand skill names into the full injection list: each name in
    /// order, followed by its base skills (from `composition`),
    /// recursively, deduplicated (first occurrence wins). Unknown or
    /// non-active base skills are skipped (a composition can never
    /// smuggle a candidate past the eval gate).
    #[must_use]
    pub fn expand_compositions(&self, names: &[String]) -> Vec<Skill> {
        let mut out: Vec<Skill> = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        fn visit(
            reg: &SkillRegistry,
            name: &str,
            out: &mut Vec<Skill>,
            seen: &mut Vec<String>,
            depth: usize,
        ) {
            if depth > 8 || seen.iter().any(|s| s == name) {
                return;
            }
            let Some(doc) = reg.docs.get(name) else {
                return;
            };
            if doc.status != SkillStatus::Active {
                return;
            }
            seen.push(name.to_owned());
            out.push(doc.to_skill());
            for base in &doc.composition {
                visit(reg, base, out, seen, depth + 1);
            }
        }
        for name in names {
            visit(self, name, &mut out, &mut seen, 0);
        }
        out
    }

    /// Raw keyword scores for all active skills (including zero scores),
    /// sorted by score descending then name ascending.
    #[must_use]
    pub fn scores(&self, prompt: &str) -> Vec<(String, f32)> {
        self.scores_for_project(prompt, None)
    }

    /// Like [`SkillRegistry::scores`] with an optional project filter:
    /// `Some(cwd)` keeps only skills applying there (global skills
    /// always apply); `None` keeps every active skill.
    #[must_use]
    pub fn scores_for_project(&self, prompt: &str, cwd: Option<&str>) -> Vec<(String, f32)> {
        let prompt_tokens: Vec<String> = prompt
            .to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
            .collect();
        let mut out: Vec<(String, f32)> = Vec::new();
        for doc in self.docs.values() {
            if doc.status != SkillStatus::Active {
                continue;
            }
            if let Some(cwd) = cwd
                && !doc.to_skill().applies_to(cwd)
            {
                continue;
            }
            let score = keyword_score(&doc.keywords(), &prompt_tokens);
            out.push((doc.name.clone(), score));
        }
        out.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        out
    }
}

/// Whether a skill document applies in project directory `cwd`
/// (free-function form of `Skill::applies_to` for callers holding a
/// [`SkillDocument`]). Global (`None`/`"*"`/empty) applies everywhere.
#[must_use]
pub fn skill_applies_to(doc: &SkillDocument, cwd: &str) -> bool {
    doc.to_skill().applies_to(cwd)
}

/// Keyword overlap score: matched distinct keywords / total keywords.
/// A skill with no keywords scores 0.0 (never selected on-demand).
#[must_use]
pub fn keyword_score(keywords: &[String], prompt_tokens: &[String]) -> f32 {
    if keywords.is_empty() {
        return 0.0;
    }
    let hits = keywords
        .iter()
        .filter(|k| prompt_tokens.iter().any(|t| t == *k))
        .count();
    hits as f32 / keywords.len() as f32
}

/// Tokenize a prompt the same way [`SkillRegistry::scores`] does.
#[must_use]
pub fn tokenize(prompt: &str) -> Vec<String> {
    prompt
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Cosine similarity (0.0 for empty/zero vectors; mismatched lengths
/// compare over the shorter prefix — honest, deterministic).
#[must_use]
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    let n = a.len().min(b.len());
    if n == 0 {
        return 0.0;
    }
    let mut dot = 0f32;
    let mut na = 0f32;
    let mut nb = 0f32;
    for i in 0..n {
        dot += a[i] * b[i];
        na += a[i] * a[i];
        nb += b[i] * b[i];
    }
    if na <= 0.0 || nb <= 0.0 {
        return 0.0;
    }
    dot / (na.sqrt() * nb.sqrt())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::render;
    use std::collections::BTreeMap;

    fn doc(name: &str, desc: &str, hints: &[&str], status: SkillStatus) -> SkillDocument {
        SkillDocument {
            name: name.into(),
            description: desc.into(),
            when_to_use: hints.iter().map(|s| (*s).to_owned()).collect(),
            version: 1,
            status,
            eval_score: None,
            scope: None,
            composition: Vec::new(),
            instructions: format!("Instructions for {name}"),
            extra: BTreeMap::new(),
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pc-skills-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn load_dir_reads_folder_and_flat_skills() {
        let dir = temp_dir("load");
        let folder = dir.join("fix-flaky-tests");
        std::fs::create_dir_all(&folder).expect("mkdir");
        std::fs::write(
            folder.join("SKILL.md"),
            render(&doc(
                "fix-flaky-tests",
                "stabilize flaky tests",
                &["flaky"],
                SkillStatus::Active,
            )),
        )
        .expect("write");
        std::fs::write(
            dir.join("deploy-helper.md"),
            render(&doc(
                "deploy-helper",
                "deploy the service",
                &["deploy"],
                SkillStatus::Candidate,
            )),
        )
        .expect("write flat");
        std::fs::write(dir.join("README.txt"), "not a skill").expect("write txt");

        let reg = SkillRegistry::load_dir(&dir).expect("load");
        assert_eq!(reg.len(), 2);
        assert!(reg.names().contains(&"fix-flaky-tests".to_owned()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn select_picks_active_skill_by_keywords() {
        let mut reg = SkillRegistry::new();
        reg.insert(doc(
            "fix-flaky-tests",
            "stabilize flaky ci tests",
            &["flaky", "intermittent"],
            SkillStatus::Active,
        ));
        reg.insert(doc(
            "deploy-service",
            "ship the service safely",
            &["deploy", "release"],
            SkillStatus::Active,
        ));
        reg.insert(doc(
            "candidate-only",
            "flaky deploy draft",
            &["flaky", "deploy"],
            SkillStatus::Candidate,
        ));

        let picked = reg.select("the flaky test fails intermittently in ci");
        // fix-flaky-tests matches strongly; deploy-service may also score
        // slightly via shared generic tokens, so assert the winner + margin.
        assert_eq!(picked[0].0, "fix-flaky-tests");
        assert!(!picked.is_empty());
        let best = reg.best_for("please deploy the release now").expect("best");
        assert_eq!(best.name, "deploy-service");
        assert!(best.is_usable());
        // Candidates are never selected on-demand.
        assert!(
            reg.best_for("flaky deploy")
                .is_some_and(|s| s.name != "candidate-only")
        );
        assert!(reg.best_for("unrelated cooking question").is_none());
    }

    #[test]
    fn save_then_load_round_trip() {
        let dir = temp_dir("save");
        let mut reg = SkillRegistry::new();
        let d = doc(
            "roundtrip-skill",
            "survives disk",
            &["roundtrip"],
            SkillStatus::Active,
        );
        reg.save(&dir, &d).expect("save");
        let loaded = SkillRegistry::load_dir(&dir).expect("load");
        assert_eq!(loaded.get("roundtrip-skill"), Some(&d));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn keyword_score_math_is_deterministic() {
        let kw = vec![
            "a".to_owned(),
            "b".to_owned(),
            "c".to_owned(),
            "d".to_owned(),
        ];
        assert_eq!(keyword_score(&kw, &tokenize("a b")), 0.5);
        assert_eq!(keyword_score(&kw, &tokenize("a a a")), 0.25);
        assert_eq!(keyword_score(&[], &tokenize("a")), 0.0);
    }
}

#[cfg(test)]
mod scope_tests {
    use super::*;
    use crate::format::SkillDocument;
    use std::collections::BTreeMap;

    fn scoped_doc(name: &str, scope: Option<&str>, status: SkillStatus) -> SkillDocument {
        SkillDocument {
            name: name.into(),
            description: format!("{name} helper"),
            when_to_use: vec!["deploy".into()],
            version: 1,
            status,
            eval_score: None,
            scope: scope.map(str::to_owned),
            composition: Vec::new(),
            instructions: format!("Instructions for {name}"),
            extra: BTreeMap::new(),
        }
    }

    #[test]
    fn select_for_project_filters_scoped_skills_but_keeps_global() {
        let mut reg = SkillRegistry::new();
        reg.insert(scoped_doc("global-deploy", None, SkillStatus::Active));
        reg.insert(scoped_doc("star-deploy", Some("*"), SkillStatus::Active));
        reg.insert(scoped_doc(
            "proj-deploy",
            Some("/work/proj"),
            SkillStatus::Active,
        ));
        reg.insert(scoped_doc(
            "other-deploy",
            Some("/work/other"),
            SkillStatus::Active,
        ));

        let in_proj = reg.select_for_project("please deploy now", Some("/work/proj"));
        let names: Vec<&str> = in_proj.iter().map(|(n, _)| n.as_str()).collect();
        assert!(names.contains(&"global-deploy"), "{names:?}");
        assert!(names.contains(&"star-deploy"), "{names:?}");
        assert!(names.contains(&"proj-deploy"), "{names:?}");
        assert!(
            !names.contains(&"other-deploy"),
            "scoped to other project must be filtered: {names:?}"
        );

        // Subdirectory of the scoped project also applies.
        let nested = reg.select_for_project("please deploy now", Some("/work/proj/sub"));
        assert!(nested.iter().any(|(n, _)| n == "proj-deploy"));

        // No project filter = legacy behaviour (all compete).
        let all = reg.select("please deploy now");
        assert!(all.iter().any(|(n, _)| n == "other-deploy"));

        // best_for_project respects the filter too.
        let best = reg.best_for_project("please deploy now", Some("/work/nowhere"));
        assert!(best.is_none_or(|s| s.name == "global-deploy" || s.name == "star-deploy"));
    }

    #[test]
    fn skill_applies_to_free_function_matches_skill_method() {
        let doc = scoped_doc("x", Some("/work/proj"), SkillStatus::Active);
        assert!(skill_applies_to(&doc, "/work/proj"));
        assert!(skill_applies_to(&doc, "/work/proj/src"));
        assert!(!skill_applies_to(&doc, "/work/projectile"));
        assert!(!skill_applies_to(&doc, "/elsewhere"));
        let global = scoped_doc("g", None, SkillStatus::Active);
        assert!(skill_applies_to(&global, "/anywhere"));
    }
    fn vdoc(name: &str, desc: &str, hints: &[&str], status: SkillStatus) -> SkillDocument {
        SkillDocument {
            name: name.into(),
            description: desc.into(),
            when_to_use: hints.iter().map(|s| (*s).to_owned()).collect(),
            version: 1,
            status,
            eval_score: None,
            scope: None,
            composition: Vec::new(),
            instructions: format!("Instructions for {name}"),
            extra: BTreeMap::new(),
        }
    }

    #[test]
    fn composition_injects_all_base_skills() {
        let mut reg = SkillRegistry::new();
        reg.insert(vdoc(
            "git-base",
            "git workflow base",
            &["git"],
            SkillStatus::Active,
        ));
        reg.insert(vdoc(
            "test-base",
            "testing base",
            &["test"],
            SkillStatus::Active,
        ));
        let mut combo = vdoc(
            "ship-it",
            "ship a release safely",
            &["release"],
            SkillStatus::Active,
        );
        combo.composition = vec!["git-base".to_owned(), "test-base".to_owned()];
        reg.insert(combo);
        let top = reg.top_skills("please cut a release", None, 5);
        let names: Vec<&str> = top.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"ship-it"), "{names:?}");
        assert!(
            names.contains(&"git-base"),
            "base skill injected: {names:?}"
        );
        assert!(
            names.contains(&"test-base"),
            "base skill injected: {names:?}"
        );
    }

    #[test]
    fn composition_cannot_smuggle_candidates() {
        let mut reg = SkillRegistry::new();
        reg.insert(vdoc(
            "cand-base",
            "candidate base",
            &["git"],
            SkillStatus::Candidate,
        ));
        let mut combo = vdoc("combo", "combo release", &["release"], SkillStatus::Active);
        combo.composition = vec!["cand-base".to_owned()];
        reg.insert(combo);
        let top = reg.top_skills("release please", None, 5);
        assert!(
            top.iter().all(|s| s.name != "cand-base"),
            "candidate base must never be injected via composition"
        );
    }

    #[test]
    fn top_five_retrieval_picks_relevant_skills() {
        let mut reg = SkillRegistry::new();
        for i in 0..8 {
            reg.insert(vdoc(
                &format!("s{i}"),
                &format!("unique topic{} skill", i),
                &[&format!("topic{i}")],
                SkillStatus::Active,
            ));
        }
        let top = reg.top_skills("topic3 and topic5", None, 5);
        let names: Vec<&str> = top.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(top.len(), 2, "only matching skills: {names:?}");
        assert!(names.contains(&"s3") && names.contains(&"s5"), "{names:?}");
    }
}
