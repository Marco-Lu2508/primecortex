//! SKILL.md file format: YAML-ish front-matter + markdown body.
//!
//! On disk a skill is one file:
//!
//! ```text
//! ---
//! name: fix-flaky-tests
//! description: Diagnose and stabilize flaky tests
//! when_to_use: tests fail intermittently, CI flakes
//! version: 1
//! status: active
//! eval_score: 0.85
//! ---
//! # Fix flaky tests
//! <instructions>
//! ```
//!
//! The parser accepts a deliberately small YAML subset (flat `key: value`
//! scalar lines, `#` comments, quoted values) so the crate stays
//! dependency-light. Round-tripping is lossless for everything the writer
//! emits; unknown front-matter keys are preserved verbatim and re-emitted.

use primecortex_types::{PrimeCortexError, Result, Skill, SkillStatus};
use std::collections::BTreeMap;

/// Parsed SKILL.md document.
#[derive(Debug, Clone, PartialEq)]
pub struct SkillDocument {
    /// Skill slug (`name`).
    pub name: String,
    /// One-line description (`description`).
    pub description: String,
    /// Optional trigger hints from `when_to_use` (comma-separated).
    pub when_to_use: Vec<String>,
    /// Schema/format version (`version`, default 1).
    pub version: u32,
    /// Lifecycle status (`status`).
    pub status: SkillStatus,
    /// Last eval score (`eval_score`).
    pub eval_score: Option<f32>,
    /// Per-project scope (`scope`): `None`/`"*"` = global (every
    /// project), otherwise a project directory the skill is
    /// restricted to (see `Skill::applies_to`).
    pub scope: Option<String>,
    /// Voyager composition: base-skill names (`composition` front-matter,
    /// comma-separated). Empty = base skill.
    pub composition: Vec<String>,
    /// Markdown body (the instructions).
    pub instructions: String,
    /// Unknown front-matter keys, preserved for round-trip.
    pub extra: BTreeMap<String, String>,
}

impl SkillDocument {
    /// Convert to the in-memory [`Skill`] used by the loop/lifecycle.
    #[must_use]
    pub fn to_skill(&self) -> Skill {
        Skill {
            name: self.name.clone(),
            description: self.description.clone(),
            instructions: self.instructions.clone(),
            status: self.status,
            scope: self.scope.clone(),
            composition: self.composition.clone(),
            eval_score: self.eval_score,
        }
    }

    /// Build a document from an in-memory skill plus trigger hints.
    #[must_use]
    pub fn from_skill(skill: &Skill, when_to_use: Vec<String>) -> Self {
        Self {
            name: skill.name.clone(),
            description: skill.description.clone(),
            when_to_use,
            version: 1,
            status: skill.status,
            eval_score: skill.eval_score,
            scope: skill.scope.clone(),
            composition: skill.composition.clone(),
            instructions: skill.instructions.clone(),
            extra: BTreeMap::new(),
        }
    }

    /// Keywords used for on-demand matching: name tokens, description
    /// tokens and `when_to_use` tokens (all lowercased).
    #[must_use]
    pub fn keywords(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut push = |t: &str| {
            let t = t.to_lowercase();
            if !t.is_empty() && !out.contains(&t) {
                out.push(t);
            }
        };
        for tok in self.name.split(|c: char| !c.is_alphanumeric()) {
            push(tok);
        }
        for tok in self.description.split_whitespace() {
            push(tok.trim_matches(|c: char| !c.is_alphanumeric()));
        }
        for hint in &self.when_to_use {
            for tok in hint.split_whitespace() {
                push(tok.trim_matches(|c: char| !c.is_alphanumeric()));
            }
        }
        out
    }
}

fn status_str(status: SkillStatus) -> &'static str {
    match status {
        SkillStatus::Candidate => "candidate",
        SkillStatus::Active => "active",
        SkillStatus::Archived => "archived",
    }
}

fn status_parse(s: &str) -> Result<SkillStatus> {
    match s.to_lowercase().as_str() {
        "candidate" => Ok(SkillStatus::Candidate),
        "active" => Ok(SkillStatus::Active),
        "archived" => Ok(SkillStatus::Archived),
        other => Err(PrimeCortexError::InvalidInput(format!(
            "SKILL.md: unknown status {other:?}"
        ))),
    }
}

/// Serialize a document to SKILL.md text (front-matter + body).
#[must_use]
pub fn render(doc: &SkillDocument) -> String {
    let mut out = String::from("---\n");
    out.push_str(&format!("name: {}\n", yaml_scalar(&doc.name)));
    out.push_str(&format!("description: {}\n", yaml_scalar(&doc.description)));
    if !doc.when_to_use.is_empty() {
        out.push_str(&format!(
            "when_to_use: {}\n",
            yaml_scalar(&doc.when_to_use.join(", "))
        ));
    }
    out.push_str(&format!("version: {}\n", doc.version));
    out.push_str(&format!("status: {}\n", status_str(doc.status)));
    if let Some(score) = doc.eval_score {
        out.push_str(&format!("eval_score: {score}\n"));
    }
    if let Some(scope) = &doc.scope {
        out.push_str(&format!("scope: {}\n", yaml_scalar(scope)));
    }
    if !doc.composition.is_empty() {
        out.push_str(&format!(
            "composition: {}\n",
            yaml_scalar(&doc.composition.join(", "))
        ));
    }
    for (k, v) in &doc.extra {
        out.push_str(&format!("{k}: {}\n", yaml_scalar(v)));
    }
    out.push_str("---\n");
    out.push_str(doc.instructions.trim_end());
    out.push('\n');
    out
}

/// Parse SKILL.md text. Errors are [`PrimeCortexError::InvalidInput`] with a
/// `SKILL.md:` prefix so callers can surface the offending file.
pub fn parse(text: &str) -> Result<SkillDocument> {
    let mut lines = text.lines();
    let first = lines.next().unwrap_or("").trim_end();
    if first != "---" {
        return Err(PrimeCortexError::InvalidInput(
            "SKILL.md: missing opening front-matter fence ---".into(),
        ));
    }
    let mut meta: BTreeMap<String, String> = BTreeMap::new();
    let mut body_start: Option<usize> = None;
    for (idx, line) in lines.enumerate() {
        if line.trim() == "---" {
            body_start = Some(idx + 2); // 1-based line of first body line (after fence)
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, value)) = trimmed.split_once(':') else {
            return Err(PrimeCortexError::InvalidInput(format!(
                "SKILL.md: malformed front-matter line {line:?} (expected key: value)"
            )));
        };
        let key = key.trim().to_owned();
        if key.is_empty() {
            return Err(PrimeCortexError::InvalidInput(format!(
                "SKILL.md: empty front-matter key in line {line:?}"
            )));
        }
        meta.insert(key, unquote(value.trim()));
    }
    let Some(start) = body_start else {
        return Err(PrimeCortexError::InvalidInput(
            "SKILL.md: missing closing front-matter fence ---".into(),
        ));
    };
    let body_lines: Vec<&str> = text.lines().skip(start).collect();
    let instructions = body_lines.join("\n").trim().to_owned();

    let name = take(&mut meta, "name").ok_or_else(|| {
        PrimeCortexError::InvalidInput("SKILL.md: missing required `name`".into())
    })?;
    if name.trim().is_empty() {
        return Err(PrimeCortexError::InvalidInput(
            "SKILL.md: `name` must not be empty".into(),
        ));
    }
    let description = take(&mut meta, "description").unwrap_or_default();
    let when_to_use = take(&mut meta, "when_to_use")
        .map(|v| {
            v.split(',')
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let version = take(&mut meta, "version")
        .map(|v| {
            v.parse::<u32>()
                .map_err(|_| PrimeCortexError::InvalidInput(format!("SKILL.md: bad version {v:?}")))
        })
        .transpose()?
        .unwrap_or(1);
    let status = take(&mut meta, "status")
        .map(|v| status_parse(&v))
        .transpose()?
        .unwrap_or(SkillStatus::Candidate);
    let scope = take(&mut meta, "scope").filter(|s| !s.is_empty());
    let composition: Vec<String> = take(&mut meta, "composition")
        .map(|v| {
            v.split(',')
                .map(|s| s.trim().trim_matches('"').to_owned())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let eval_score = take(&mut meta, "eval_score")
        .map(|v| {
            v.parse::<f32>().map_err(|_| {
                PrimeCortexError::InvalidInput(format!("SKILL.md: bad eval_score {v:?}"))
            })
        })
        .transpose()?;

    Ok(SkillDocument {
        name,
        description,
        when_to_use,
        version,
        status,
        eval_score,
        scope,
        composition,
        instructions,
        extra: meta,
    })
}

fn take(map: &mut BTreeMap<String, String>, key: &str) -> Option<String> {
    map.remove(key)
}

fn yaml_scalar(value: &str) -> String {
    let needs_quote = value.is_empty()
        || value.contains(':')
        || value.contains('#')
        || value.contains('\n')
        || value != value.trim();
    if needs_quote {
        format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        value.to_owned()
    }
}

fn unquote(value: &str) -> String {
    let v = value.trim();
    if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        let inner = &v[1..v.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some(next) => out.push(next),
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        out
    } else {
        v.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> SkillDocument {
        SkillDocument {
            name: "fix-flaky-tests".into(),
            description: "Diagnose and stabilize flaky tests".into(),
            when_to_use: vec!["tests fail intermittently".into(), "CI flakes".into()],
            version: 1,
            status: SkillStatus::Active,
            eval_score: Some(0.85),
            scope: None,
            composition: Vec::new(),
            instructions: "# Fix flaky tests\n\nRepeat the failing test 20 times first.".into(),
            extra: BTreeMap::from([("provenance".to_owned(), "background_review".to_owned())]),
        }
    }

    #[test]
    fn render_parse_round_trip_is_lossless() {
        let doc = sample();
        let text = render(&doc);
        let back = parse(&text).expect("parse");
        assert_eq!(back, doc);
    }

    #[test]
    fn parse_minimal_front_matter_defaults() {
        let text = "---\nname: tiny\ndescription: Does tiny things\n---\nDo the tiny thing.\n";
        let doc = parse(text).expect("parse");
        assert_eq!(doc.name, "tiny");
        assert_eq!(doc.status, SkillStatus::Candidate);
        assert_eq!(doc.version, 1);
        assert_eq!(doc.eval_score, None);
        assert_eq!(doc.instructions, "Do the tiny thing.");
    }

    #[test]
    fn parse_rejects_missing_name_and_unclosed_fence() {
        assert!(parse("---\ndescription: x\n---\nbody").is_err());
        assert!(parse("---\nname: x\ndescription: y\n").is_err());
        assert!(parse("no fence at all").is_err());
        assert!(parse("").is_err());
        assert!(parse("---\n: bad\n---\nbody").is_err());
    }

    #[test]
    fn parse_rejects_bad_status_and_score() {
        assert!(parse("---\nname: x\nstatus: bogus\n---\nbody").is_err());
        assert!(parse("---\nname: x\neval_score: high\n---\nbody").is_err());
    }

    #[test]
    fn quoted_scalars_round_trip() {
        let doc = SkillDocument {
            name: "quoted".into(),
            description: "Has: a colon and \"quotes\"".into(),
            when_to_use: Vec::new(),
            version: 2,
            status: SkillStatus::Candidate,
            eval_score: None,
            scope: None,
            composition: Vec::new(),
            instructions: "Body".into(),
            extra: BTreeMap::new(),
        };
        let back = parse(&render(&doc)).expect("parse");
        assert_eq!(back, doc);
    }

    #[test]
    fn keywords_cover_name_description_and_hints() {
        let doc = sample();
        let kw = doc.keywords();
        assert!(kw.contains(&"fix".to_owned()));
        assert!(kw.contains(&"flaky".to_owned()));
        assert!(kw.contains(&"intermittently".to_owned()));
    }
}
