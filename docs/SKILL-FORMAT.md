# Skill format (`SKILL.md`)

A skill on disk is one Markdown file per skill:
`<data-dir>/skills/<name>/SKILL.md`. The parser lives in
`primecortex-skills::format` (`SkillDocument`, `parse`, `render`) and
deliberately accepts a small YAML subset (flat `key: value` scalar
lines, `#` comments, quoted values) so the crate stays
dependency-light. Round-tripping is lossless for everything the
writer emits; unknown front-matter keys are preserved verbatim and
re-emitted.

## Example

```markdown
---
name: fix-flaky-tests
description: Diagnose and stabilize flaky tests
when_to_use: tests fail intermittently, CI flakes
version: 1
status: active
eval_score: 0.85
---
# Fix flaky tests
<instructions>
```

## Front-matter fields

| Key | Required | Default | Meaning |
|---|---|---|---|
| `name` | **yes**, non-empty | — | Skill slug; also the directory name under `skills/` |
| `description` | no | `""` | One-line summary (used for keyword matching) |
| `when_to_use` | no | `[]` | Comma-separated trigger hints (keyword matching) |
| `version` | no | `1` | Format/schema version (u32) |
| `status` | no | `candidate` | Lifecycle: `candidate` \| `active` \| `archived` |
| `eval_score` | no | none | Last eval score (f32) |

Unknown keys are kept in `SkillDocument.extra` and re-emitted on write
(verbatim round-trip).

## Body

Everything after the closing `---` fence is the instructions text
(trimmed). The body is what gets handed to the agent when the skill
is selected/applied.

## Parse errors

All errors are `PrimeCortexError::InvalidInput` with a `SKILL.md:`
prefix, e.g. `missing opening front-matter fence`, `unknown status`,
`bad version`, `bad eval_score`, `missing required name`. A malformed
file fails loudly instead of being silently skipped.

## Lifecycle

- New skills start as `candidate`.
- Promotion (`skills promote <name> --score E`, backed by
  `primecortex_skills::lifecycle::PROMOTION_THRESHOLD = 0.7`) requires
  an eval score ≥ 0.7 that beats the incumbent; anything less is
  refused honestly.
- `primecortex skills list|select "<prompt>"|show <name>` operate on
  this format; `select` matches keywords from name/description/
  `when_to_use` tokens.
- Extraction from transcripts (`extract_candidate`) is **heuristic**,
  not model-assisted distillation (see `docs/LEARNING-SYSTEM.md` for
  the learning-system view and its limits).
