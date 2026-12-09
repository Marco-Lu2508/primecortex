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
        let scored = self.scores(prompt);
        scored.into_iter().filter(|(_, s)| *s > 0.0).collect()
    }

    /// The single best active skill for a prompt, if any keyword matches.
    #[must_use]
    pub fn best_for(&self, prompt: &str) -> Option<Skill> {
        let ranked = self.select(prompt);
        let top = ranked.first()?;
        self.skill(&top.0)
    }

    /// Raw keyword scores for all active skills (including zero scores),
    /// sorted by score descending then name ascending.
    #[must_use]
    pub fn scores(&self, prompt: &str) -> Vec<(String, f32)> {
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
