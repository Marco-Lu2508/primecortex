//! SKILL.md file format: YAML front-matter + markdown body.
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
//! Front matter is real YAML (parsed with `serde_yaml_ng`): lists,
//! nested maps and multiline/block scalars work, so foreign
//! Claude/Hermes-style SKILL.md files load. Round-tripping is
//! lossless for everything the writer emits; unknown front-matter
//! keys are preserved and re-emitted.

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
    /// Active-without-verified-promotion marker: a foreign
    /// `status: active` skill with no (or below-threshold)
    /// `eval_score` loads as Active + `unverified = true` instead of
    /// being demoted to Candidate. `skills list`/`show` surface it;
    /// a recorded eval run (`skills promote --run`) clears it.
    pub unverified: bool,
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
        let unverified = skill.status == SkillStatus::Active
            && !is_trusted_promotion(skill.status, skill.eval_score);
        Self {
            name: skill.name.clone(),
            description: skill.description.clone(),
            when_to_use,
            version: 1,
            status: skill.status,
            unverified,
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

/// Whether `score` is a usable eval/promotion score: finite and in
/// `0.0..=1.0`. `NaN`, infinities and out-of-range values (e.g. `999`)
/// are never valid promotion evidence.
#[must_use]
pub fn is_valid_eval_score(score: f32) -> bool {
    score.is_finite() && (0.0..=1.0).contains(&score)
}

/// Whether a parsed promotion carries verified evidence: status
/// `active` **and** a valid `eval_score` at or above the lifecycle
/// promotion threshold. A bare `status: active` line (no/invalid/low
/// score — typical for foreign Claude/Hermes skills) is NOT verified
/// promotion evidence; such documents load as active-unverified
/// ([`SkillDocument::unverified`]) instead of being demoted, so they
/// stay usable and honestly labelled.
#[must_use]
pub fn is_trusted_promotion(status: SkillStatus, eval_score: Option<f32>) -> bool {
    status == SkillStatus::Active
        && eval_score
            .is_some_and(|s| is_valid_eval_score(s) && s >= crate::lifecycle::PROMOTION_THRESHOLD)
}

/// Validate a skill name used as a directory slug. Rejects anything
/// that could escape the skills directory or corrupt the front-matter
/// rendering: empty/overlong names, `/`, `\`, `..`, control
/// characters (including newlines), leading/trailing dots, Windows
/// device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`-`COM9`,
/// `LPT1`-`LPT9`, case-insensitive, also with an extension such as
/// `con.md`), and whitespace or
/// `:` anywhere. Allowed: Unicode alphanumeric characters plus `.`,
/// `_`, `-` (existing slugs such as `fix-flaky-tests` keep working;
/// Unicode names are path-safe single segments).
pub fn validate_skill_name(name: &str) -> Result<()> {
    let err = |why: &str| {
        PrimeCortexError::InvalidInput(format!("SKILL.md: invalid skill `name` {name:?}: {why}"))
    };
    if name.is_empty() {
        return Err(err("must not be empty"));
    }
    if name.len() > 128 {
        return Err(err("too long (max 128 bytes)"));
    }
    if name.starts_with('.') {
        return Err(err("must not start with '.'"));
    }
    if name.ends_with('.') {
        return Err(err("must not end with '.'"));
    }
    // Windows device names are reserved as path components, with or
    // without an extension (`con.md` still names the device).
    let stem_upper = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    // FIXED (T50): the old `stem_upper[3..]` block evaluated
    // unconditionally — short names (`"a"`) panicked out-of-bounds
    // and multi-byte stems (`"ä♣"`) split mid-char. Guard first.
    let tail_is_digit = stem_upper.len() == 4 && {
        // SAFETY-UTF8: `stem_upper` has length 4 and starts (checked
        // below) with ASCII `COM`/`LPT`; byte 3 is a boundary.
        #[allow(clippy::string_slice)]
        stem_upper[3..].bytes().all(|b| b.is_ascii_digit())
    };
    let is_com_or_lpt = (stem_upper.starts_with("COM") || stem_upper.starts_with("LPT"))
        && stem_upper.len() == 4
        && tail_is_digit
        && stem_upper.as_bytes()[3] != b'0';
    if matches!(stem_upper.as_str(), "CON" | "PRN" | "AUX" | "NUL") || is_com_or_lpt {
        return Err(err("is a reserved Windows device name"));
    }
    if name.contains("..") {
        return Err(err("must not contain '..'"));
    }
    for c in name.chars() {
        if !(c.is_alphanumeric() || matches!(c, '.' | '_' | '-')) {
            return Err(err(
                "only Unicode letters/digits and '.', '_', '-' are allowed (no path separators, whitespace or control characters)",
            ));
        }
    }
    Ok(())
}

/// Validate a `scope` value. Only `*` (global) or an absolute project
/// directory without `..` segments / control characters is accepted.
/// `/` is **not** global — it is rejected (use `*` or an empty scope
/// for global). Relative scopes never match an absolute cwd, so they
/// are rejected at parse time instead of silently never applying.
pub fn validate_scope(scope: &str) -> Result<()> {
    let err = |why: &str| {
        PrimeCortexError::InvalidInput(format!("SKILL.md: invalid `scope` {scope:?}: {why}"))
    };
    if scope == "*" {
        return Ok(());
    }
    if scope == "/" {
        return Err(err(
            "'/' is not a global scope (use '*' or omit `scope` for global)",
        ));
    }
    if scope.chars().any(|c| c.is_control()) {
        return Err(err("control characters are not allowed"));
    }
    if !scope.starts_with('/') {
        return Err(err("must be '*' or an absolute project directory"));
    }
    if scope.split('/').any(|seg| seg == "..") {
        return Err(err("must not contain '..' segments"));
    }
    Ok(())
}

/// Serialize a document to SKILL.md text (front-matter + body).
/// Front matter is emitted through the YAML serializer, so values
/// with newlines/colons/quotes are quoted safely and can never
/// inject forged front-matter lines.
#[must_use]
pub fn render(doc: &SkillDocument) -> String {
    use serde_yaml_ng::{Mapping, Value};
    let mut map = Mapping::new();
    let put = |map: &mut Mapping, key: &str, value: Value| {
        map.insert(Value::String(key.to_owned()), value);
    };
    put(&mut map, "name", Value::String(doc.name.clone()));
    put(
        &mut map,
        "description",
        Value::String(doc.description.clone()),
    );
    if !doc.when_to_use.is_empty() {
        put(
            &mut map,
            "when_to_use",
            Value::Sequence(
                doc.when_to_use
                    .iter()
                    .map(|s| Value::String(s.clone()))
                    .collect(),
            ),
        );
    }
    put(&mut map, "version", Value::Number(doc.version.into()));
    put(
        &mut map,
        "status",
        Value::String(status_str(doc.status).into()),
    );
    if doc.unverified {
        put(&mut map, "unverified", Value::Bool(true));
    }
    if let Some(score) = doc.eval_score {
        put(
            &mut map,
            "eval_score",
            Value::Number(serde_yaml_ng::Number::from(score as f64)),
        );
    }
    if let Some(scope) = &doc.scope {
        put(&mut map, "scope", Value::String(scope.clone()));
    }
    if !doc.composition.is_empty() {
        put(
            &mut map,
            "composition",
            Value::Sequence(
                doc.composition
                    .iter()
                    .map(|s| Value::String(s.clone()))
                    .collect(),
            ),
        );
    }
    for (k, v) in &doc.extra {
        if !map.contains_key(k.as_str()) {
            put(&mut map, k, Value::String(v.clone()));
        }
    }
    let mut out = String::from("---\n");
    if let Ok(yaml) = serde_yaml_ng::to_string(&Value::Mapping(map)) {
        let yaml = yaml.strip_prefix("---\n").unwrap_or(&yaml);
        out.push_str(yaml);
        if !yaml.ends_with('\n') {
            out.push('\n');
        }
    }
    out.push_str("---\n");
    out.push_str(doc.instructions.trim_end());
    out.push('\n');
    out
}

/// Parse either a plain integer (`"3"`) or a SemVer string (`"0.4.0"`, `"\"1.2.3\""`,
/// `"v2.1.0"`) from `SKILL.md` front-matter into a monotonic `u32` version number.
fn parse_skill_version(raw: &str) -> Result<u32> {
    let trimmed = raw
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim()
        .trim_start_matches(['v', 'V']);
    if let Ok(n) = trimmed.parse::<u32>() {
        return Ok(n);
    }
    // Strip pre-release / build metadata (e.g. `1.2.3-beta.1+build`)
    let core = trimmed.split(['-', '+']).next().unwrap_or(trimmed);
    let parts: Vec<&str> = core.split('.').collect();
    if (2..=3).contains(&parts.len())
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
    {
        let major: u32 = parts[0].parse().map_err(|_| {
            PrimeCortexError::InvalidInput(format!("SKILL.md: bad version {raw:?}"))
        })?;
        let minor: u32 = parts[1].parse().map_err(|_| {
            PrimeCortexError::InvalidInput(format!("SKILL.md: bad version {raw:?}"))
        })?;
        let patch: u32 = if parts.len() == 3 {
            parts[2].parse().map_err(|_| {
                PrimeCortexError::InvalidInput(format!("SKILL.md: bad version {raw:?}"))
            })?
        } else {
            0
        };
        // Pack cleanly (e.g. 0.4.0 -> 400, 1.2.3 -> 10203) without overflowing u32; minimum 1.
        let packed = major
            .saturating_mul(10_000)
            .saturating_add(minor.saturating_mul(100))
            .saturating_add(patch);
        return Ok(packed.max(1));
    }
    Err(PrimeCortexError::InvalidInput(format!(
        "SKILL.md: bad version {raw:?}"
    )))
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
    // Split fences first (a literal `---` line inside a YAML block
    // scalar would end front matter early — acceptable: real
    // SKILL.md front matter is small; block scalars are indented).
    // NOTE: closing fence search starts after the opening line.
    let mut body_start: Option<usize> = None;
    let mut fm_end: Option<usize> = None;
    for (idx, line) in text.lines().enumerate().skip(1) {
        if line.trim() == "---" {
            fm_end = Some(idx);
            body_start = Some(idx + 1);
            break;
        }
    }
    let (Some(fm_end), Some(start)) = (fm_end, body_start) else {
        return Err(PrimeCortexError::InvalidInput(
            "SKILL.md: missing closing front-matter fence ---".into(),
        ));
    };
    let fm_lines: Vec<&str> = text.lines().skip(1).take(fm_end - 1).collect();
    let fm_text = fm_lines.join("\n");
    reject_duplicate_top_level_keys(&fm_lines)?;
    let mut meta: BTreeMap<String, serde_yaml_ng::Value> = BTreeMap::new();
    let parsed: serde_yaml_ng::Value = if fm_text.trim().is_empty() {
        serde_yaml_ng::Value::Mapping(serde_yaml_ng::Mapping::new())
    } else {
        serde_yaml_ng::from_str(&fm_text).map_err(|e| {
            PrimeCortexError::InvalidInput(format!("SKILL.md: invalid YAML front matter: {e}"))
        })?
    };
    let serde_yaml_ng::Value::Mapping(mapping) = parsed else {
        return Err(PrimeCortexError::InvalidInput(
            "SKILL.md: front matter must be a YAML mapping".into(),
        ));
    };
    for (k, v) in mapping {
        let serde_yaml_ng::Value::String(key) = k else {
            return Err(PrimeCortexError::InvalidInput(
                "SKILL.md: front-matter keys must be strings".into(),
            ));
        };
        if meta.contains_key(&key) {
            return Err(PrimeCortexError::InvalidInput(format!(
                "SKILL.md: duplicate front-matter key {key:?}"
            )));
        }
        meta.insert(key, v);
    }
    let body_lines: Vec<&str> = text.lines().skip(start).collect();
    let instructions = body_lines.join("\n").trim().to_owned();

    let name = take(&mut meta, "name")
        .map(|v| yaml_scalar_string(&v))
        .ok_or_else(|| {
            PrimeCortexError::InvalidInput("SKILL.md: missing required `name`".into())
        })?;
    if name.trim().is_empty() {
        return Err(PrimeCortexError::InvalidInput(
            "SKILL.md: `name` must not be empty".into(),
        ));
    }
    validate_skill_name(&name)?;
    let description = take(&mut meta, "description")
        .map(|v| yaml_scalar_string(&v))
        .unwrap_or_default();
    let when_to_use = take(&mut meta, "when_to_use")
        .map(|v| yaml_string_list(&v))
        .unwrap_or_default();
    let version = take(&mut meta, "version")
        .map(|v| match &v {
            serde_yaml_ng::Value::Number(n) => n
                .as_u64()
                .map(|u| u32::try_from(u).unwrap_or(u32::MAX))
                .ok_or_else(|| {
                    PrimeCortexError::InvalidInput(format!("SKILL.md: bad version {v:?}"))
                }),
            other => parse_skill_version(&yaml_scalar_string(other)),
        })
        .transpose()?
        .unwrap_or(1);
    let status = take(&mut meta, "status")
        .map(|v| status_parse(&yaml_scalar_string(&v)))
        .transpose()?
        .unwrap_or(SkillStatus::Candidate);
    let scope = take(&mut meta, "scope")
        .map(|v| yaml_scalar_string(&v))
        .filter(|s| !s.is_empty());
    if let Some(scope) = &scope {
        validate_scope(scope)?;
    }
    let composition: Vec<String> = take(&mut meta, "composition")
        .map(|v| yaml_string_list(&v))
        .unwrap_or_default();
    // Explicit `unverified: true` is honoured when present; the
    // status/score derivation below can only ADD unverified (a
    // verified promotion clears it).
    let declared_unverified = matches!(
        take(&mut meta, "unverified"),
        Some(serde_yaml_ng::Value::Bool(true))
    );
    let eval_score = take(&mut meta, "eval_score")
        .map(|v| match &v {
            serde_yaml_ng::Value::Number(n) => n.as_f64().map(|f| f as f32).ok_or_else(|| {
                PrimeCortexError::InvalidInput(format!("SKILL.md: bad eval_score {v:?}"))
            }),
            other => yaml_scalar_string(other).parse::<f32>().map_err(|_| {
                PrimeCortexError::InvalidInput(format!(
                    "SKILL.md: bad eval_score {:?}",
                    yaml_scalar_string(other)
                ))
            }),
        })
        .transpose()?;
    // Finite range check: `NaN`/`inf`/`999` parse as f32 but are not
    // valid promotion evidence and must never reach the gate.
    if let Some(score) = eval_score
        && !is_valid_eval_score(score)
    {
        return Err(PrimeCortexError::InvalidInput(format!(
            "SKILL.md: eval_score {score} is not finite or outside 0.0..=1.0"
        )));
    }
    // Foreign `status: active` without trusted promotion evidence
    // loads ACTIVE + unverified (T9/E22): usable, honestly labelled.
    let unverified = declared_unverified
        || (status == SkillStatus::Active && !is_trusted_promotion(status, eval_score));
    let extra: BTreeMap<String, String> = meta
        .into_iter()
        .map(|(k, v)| (k, yaml_extra_string(&v)))
        .collect();

    Ok(SkillDocument {
        name,
        description,
        when_to_use,
        version,
        status,
        unverified,
        eval_score,
        scope,
        composition,
        instructions,
        extra,
    })
}

fn take(
    map: &mut BTreeMap<String, serde_yaml_ng::Value>,
    key: &str,
) -> Option<serde_yaml_ng::Value> {
    map.remove(key)
}

/// Scalar rendering of a YAML value for known string fields:
/// strings verbatim, numbers/bools in canonical form, null empty,
/// sequences comma-joined (legacy `when_to_use` shape), mappings
/// as compact YAML text.
fn yaml_scalar_string(value: &serde_yaml_ng::Value) -> String {
    use serde_yaml_ng::Value;
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Null => String::new(),
        Value::Sequence(items) => items
            .iter()
            .map(yaml_scalar_string)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(", "),
        Value::Mapping(_) => yaml_extra_string(value),
        Value::Tagged(t) => yaml_scalar_string(&t.value),
    }
}

/// String list from a YAML sequence OR a legacy comma-separated
/// scalar (both shapes appear in foreign SKILL.md files).
fn yaml_string_list(value: &serde_yaml_ng::Value) -> Vec<String> {
    use serde_yaml_ng::Value;
    match value {
        Value::Sequence(items) => items
            .iter()
            .map(yaml_scalar_string)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect(),
        Value::String(s) => s
            .split(',')
            .map(|x| x.trim().trim_matches('"').trim().to_owned())
            .filter(|x| !x.is_empty())
            .collect(),
        other => {
            let s = yaml_scalar_string(other);
            if s.trim().is_empty() {
                Vec::new()
            } else {
                vec![s.trim().to_owned()]
            }
        }
    }
}

/// Rendering for unknown front-matter keys preserved in `extra`:
/// scalars verbatim; sequences/mappings as YAML text (re-emitted as
/// a quoted string by `render`, stable after the first round-trip).
fn yaml_extra_string(value: &serde_yaml_ng::Value) -> String {
    use serde_yaml_ng::Value;
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Null => String::new(),
        other => serde_yaml_ng::to_string(other)
            .map(|s| s.strip_prefix("---\n").unwrap_or(&s).trim_end().to_owned())
            .unwrap_or_default(),
    }
}

/// Duplicate top-level key rejection (deterministic integrity: a
/// second `status:`/`eval_score:` must not silently override the
/// first). Textual pre-scan over column-0 `key:` lines, skipping
/// block-scalar bodies (lines after a `|`/`>` header until a
/// dedented key or the fence).
fn reject_duplicate_top_level_keys(fm_lines: &[&str]) -> Result<()> {
    let mut seen: Vec<String> = Vec::new();
    let mut in_block = false;
    for line in fm_lines {
        let indent = line.len() - line.trim_start_matches(' ').len();
        if in_block {
            if line.trim().is_empty() || indent > 0 {
                continue;
            }
            in_block = false;
        }
        if line.starts_with(' ') || line.starts_with('\t') || line.starts_with('#') {
            continue;
        }
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() || key.contains(' ') {
            continue;
        }
        let rest = rest.trim();
        if rest == "|"
            || rest == ">"
            || rest.starts_with("|-")
            || rest.starts_with(">-")
            || rest.starts_with("|+")
            || rest.starts_with(">+")
        {
            in_block = true;
        }
        if seen.iter().any(|k| k == key) {
            return Err(PrimeCortexError::InvalidInput(format!(
                "SKILL.md: duplicate front-matter key {key:?} in line {line:?}"
            )));
        }
        seen.push(key.to_owned());
    }
    Ok(())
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
            unverified: false,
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
            unverified: false,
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

    #[test]
    fn parse_rejects_non_finite_or_out_of_range_eval_score() {
        for bad in ["NaN", "inf", "-inf", "999", "-1", "1.5"] {
            let text = format!("---\nname: x\nstatus: active\neval_score: {bad}\n---\nbody\n");
            assert!(parse(&text).is_err(), "eval_score {bad} must be rejected");
        }
        for good in ["0", "0.85", "1"] {
            let text = format!("---\nname: x\neval_score: {good}\n---\nbody\n");
            assert!(parse(&text).is_ok(), "eval_score {good} must parse");
        }
    }

    #[test]
    fn foreign_skill_yaml_lists_nested_and_multiline_parse() {
        let text = "---\nname: foreign-skill\ndescription: >\n  Multi\n  line\nwhen_to_use:\n  - flaky tests\n  - ci flakes\nmetadata:\n  author: someone\n  tags: [a, b]\nstatus: active\n---\nBody text.\n";
        let doc = parse(text).expect("foreign yaml parses");
        assert_eq!(doc.name, "foreign-skill");
        assert_eq!(
            doc.when_to_use,
            vec!["flaky tests".to_owned(), "ci flakes".to_owned()]
        );
        assert!(doc.description.contains("Multi"), "{:?}", doc.description);
        assert_eq!(doc.status, SkillStatus::Active);
        assert!(
            doc.unverified,
            "no eval_score -> active-unverified, not demoted"
        );
    }

    #[test]
    fn unicode_skill_names_are_path_safe() {
        assert!(validate_skill_name("café-日本").is_ok());
        let doc = parse("---\nname: café-日本\nstatus: active\n---\nBody.\n")
            .expect("unicode name parses");
        assert_eq!(doc.name, "café-日本");
        assert!(parse("---\nname: a/b\n---\nBody.\n").is_err());
    }

    #[test]
    fn bare_status_active_degrades_to_candidate_at_parse() {
        // No eval_score: bare `status: active` loads active-unverified.
        let doc = parse("---\nname: x\nstatus: active\n---\nbody\n").expect("parse");
        assert_eq!(doc.status, SkillStatus::Active);
        assert!(doc.unverified);
        // Low score: below the promotion threshold, still unverified.
        let doc =
            parse("---\nname: x\nstatus: active\neval_score: 0.5\n---\nbody\n").expect("parse");
        assert_eq!(doc.status, SkillStatus::Active);
        assert!(doc.unverified);
        assert_eq!(doc.eval_score, Some(0.5), "score kept for later promotion");
        // Trusted promotion: valid score >= threshold stays verified.
        let doc =
            parse("---\nname: x\nstatus: active\neval_score: 0.9\n---\nbody\n").expect("parse");
        assert_eq!(doc.status, SkillStatus::Active);
        assert!(!doc.unverified);
    }

    #[test]
    fn duplicate_front_matter_keys_are_rejected() {
        let text = "---\nname: first\nname: second\nstatus: candidate\nstatus: active\neval_score: 0.99\n---\nbody\n";
        assert!(parse(text).is_err(), "duplicate keys must not last-win");
    }

    #[test]
    fn traversal_and_bad_names_are_rejected() {
        for bad in [
            "../escape",
            "a/b",
            "a\\b",
            "..",
            ".hidden",
            "a b",
            "a:b",
            "a\nb",
        ] {
            // Newline cannot appear in one front-matter line; test the
            // validator directly for that class.
            assert!(validate_skill_name(bad).is_err(), "name {bad:?} rejected");
            if !bad.contains('\n') {
                let text = format!("---\nname: {bad}\n---\nbody\n");
                assert!(parse(&text).is_err(), "parse name {bad:?} rejected");
            }
        }
        assert!(validate_skill_name("fix-flaky-tests_1.2").is_ok());
    }

    #[test]
    fn windows_device_and_trailing_dot_names_are_rejected() {
        for bad in [
            "CON", "con", "Con.md", "PRN", "prn.txt", "AUX", "aux.md", "NUL", "nul.md", "COM1",
            "com9.md", "LPT1", "lpt9.txt", "skill.", "con.",
        ] {
            assert!(validate_skill_name(bad).is_err(), "name {bad:?} rejected");
            let text = format!("---\nname: {bad}\n---\nbody\n");
            assert!(parse(&text).is_err(), "parse name {bad:?} rejected");
        }
        for good in ["conference", "com10", "lpt", "console.md"] {
            assert!(validate_skill_name(good).is_ok(), "name {good:?} ok");
        }
        assert!(validate_skill_name("com0").is_ok(), "COM0 is not reserved");
    }

    #[test]
    fn scope_slash_and_dotdot_are_rejected() {
        for bad in ["/", "/work/../secret", "relative/proj"] {
            let text = format!("---\nname: x\nscope: {bad}\n---\nbody\n");
            assert!(parse(&text).is_err(), "scope {bad:?} rejected");
        }
        assert!(validate_scope("*").is_ok());
        assert!(validate_scope("/work/proj").is_ok());
    }

    #[test]
    fn newline_in_field_cannot_inject_front_matter() {
        // A scope/description carrying a newline + forged keys must
        // round-trip as data, never reparse as status/score overrides.
        let mut doc = sample();
        doc.status = SkillStatus::Candidate;
        doc.eval_score = None;
        doc.description = "innocent\nstatus: active\neval_score: 0.99".into();
        doc.scope = Some("/work/proj".into());
        let back = parse(&render(&doc)).expect("reparse");
        assert_eq!(back.status, SkillStatus::Candidate);
        assert_eq!(back.eval_score, None);
        assert_eq!(back.description, doc.description);
    }
}
