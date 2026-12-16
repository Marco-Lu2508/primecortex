//! `skills` subcommand: list/select/promote/show/extract/audit over
//! the data-dir skill registry.

use super::*;

pub(crate) async fn cmd_skills(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let rest_all: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    // `--force`, `--force-unverified` and `--run <id>` are scoped to
    // `promote` here; peel them before the shared Flags parser
    // rejects unknown flags.
    let force_promote = rest_all.iter().any(|a| a == "--force");
    let force_unverified = rest_all.iter().any(|a| a == "--force-unverified");
    let mut eval_run_id: Option<String> = None;
    let mut rest_owned: Vec<String> = Vec::new();
    let mut skip_next = false;
    for a in rest_all {
        if skip_next {
            skip_next = false;
            continue;
        }
        if a == "--force" || a == "--force-unverified" {
            continue;
        }
        if a == "--run" || a == "--eval-run" {
            skip_next = true;
            continue;
        }
        if let Some(v) = a
            .strip_prefix("--run=")
            .or_else(|| a.strip_prefix("--eval-run="))
        {
            eval_run_id = Some(v.to_owned());
            continue;
        }
        rest_owned.push(a.clone());
    }
    // Value-taking --run form: recover the id from the raw args.
    if eval_run_id.is_none() {
        let mut it = rest_all.iter();
        while let Some(a) = it.next() {
            if a == "--run" || a == "--eval-run" {
                eval_run_id = it.next().cloned();
                break;
            }
        }
    }
    let rest: &[String] = &rest_owned;
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);

    match sub {
        "list" => {
            let reg = load_skills(&dir)?;
            if reg.is_empty() {
                println!(
                    "no skills installed ({} does not exist yet)",
                    skills_dir(&dir).display()
                );
                return Ok(());
            }
            for name in reg.names() {
                if let Some(doc) = reg.get(&name) {
                    println!(
                        "{} [{}] {}{}",
                        doc.name,
                        status_label(doc.status),
                        doc.description,
                        if doc.unverified {
                            " (active-unverified)"
                        } else {
                            ""
                        }
                    );
                }
            }
            Ok(())
        }
        "select" => {
            let prompt = flags.common.positional.join(" ");
            if prompt.trim().is_empty() {
                eprintln!("usage: primecortex skills select \"<prompt>\"");
                std::process::exit(2);
            }
            let reg = load_skills(&dir)?;
            let picked = reg.select_for_project(&prompt, Some(&cwd(&flags)));
            if picked.is_empty() {
                println!("no active skill matches {prompt:?}");
                return Ok(());
            }
            for (name, score) in &picked {
                println!("{name} (score {score:.2})");
            }
            Ok(())
        }
        "promote" => {
            // Usage: skills promote <name> --run <eval-run-id> [--force]
            //   | skills promote <name> --score E --force-unverified [--force]
            // Verified path: score comes from a recorded eval run
            // (`primecortex eval` writes `<data>/eval-runs/<id>.json`
            // with a content hash; tampered records fail promotion).
            // A manual `--score` alone NEVER promotes verified anymore;
            // with `--force-unverified` it promotes as active-unverified,
            // marked in front matter.
            let name = flags
                .common
                .positional
                .first()
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("usage: skills promote <name> [--score E]"))?;
            // Name is a store slug: traversal/control names refused
            // before any lookup or save touches a path.
            if let Err(e) = primecortex_skills::validate_skill_name(&name) {
                eprintln!("{e}");
                std::process::exit(2);
            }
            // Evidence resolution (T9/E14, G2): a recorded run is
            // promotion evidence only when it is a LIVE run BOUND to
            // this skill's current SKILL.md bytes with a winning
            // arm B (`check_skill_promotion`, enforced below once
            // the skill file is located). Contract runs, unbound
            // runs, runs for another skill and stale-byte runs are
            // refused by name. `--force-unverified` is the only
            // bypass: it skips that evidence check (score still
            // comes from the record / `--score`) and the skill is
            // written `unverified: true`. A manual `--score` alone
            // NEVER promotes verified.
            let mut bound_record: Option<primecortex_eval::EvalRunRecord> = None;
            let (mut score, verified_run): (f32, Option<String>) = if let Some(run_id) =
                &eval_run_id
            {
                match primecortex_eval::load_eval_run(&dir, run_id) {
                    Ok(record) => {
                        let evidence_score =
                            record.skill.as_ref().map_or(record.mean, |b| b.arm_b_mean);
                        bound_record = Some(record);
                        if force_unverified {
                            (evidence_score, None)
                        } else {
                            (evidence_score, Some(run_id.clone()))
                        }
                    }
                    Err(e) => {
                        eprintln!("promotion refused: {e}");
                        eprintln!(
                            "record a run first (primecortex eval), then promote with --run <id>"
                        );
                        std::process::exit(2);
                    }
                }
            } else if let Some(manual) = flags.cmd.score.or_else(|| scan_score(rest)) {
                if !force_unverified {
                    eprintln!(
                        "promotion refused: a manual --score is not promotion evidence anymore; \
                         use --run <eval-run-id> (recorded eval run) or --score E --force-unverified \
                         to promote as active-unverified"
                    );
                    std::process::exit(2);
                }
                (manual, None)
            } else {
                eprintln!(
                    "usage: skills promote <name> --run <eval-run-id> [--force] | \
                     skills promote <name> --score E --force-unverified [--force]"
                );
                std::process::exit(2);
            };
            // The claimed score alone is never trusted: it must be a
            // finite 0..=1 value (NaN/inf/999 refused here AND in the
            // library gate `promote_if_better`), clear the threshold,
            // and beat the incumbent (checked below).
            if !primecortex_skills::is_valid_eval_score(score) {
                eprintln!("invalid score {score}: must be finite and in 0..=1 (promotion refused)");
                std::process::exit(2);
            }
            let root = skills_dir(&dir);
            ensure_dir(&root)?;
            let mut reg = load_skills(&dir)?;
            let Some(existing) = reg.get(&name).cloned() else {
                eprintln!("skill {name:?} not found under {}", root.display());
                std::process::exit(1);
            };
            // G2 evidence gate (verified path only; the
            // --force-unverified bypass already routed to None
            // above): the run must be live, bound to this skill's
            // current SKILL.md bytes, with arm B >= threshold and
            // strictly above arm A. Refusals name the reason and
            // exit non-zero before anything is written.
            if let Some(run_id) = &verified_run {
                let Some(record) = &bound_record else {
                    eprintln!("promotion refused: eval run {run_id:?} could not be loaded");
                    std::process::exit(2);
                };
                let Some(skill_file) = reg.file_path(&name) else {
                    eprintln!(
                        "promotion refused: skill {name:?} has no backing SKILL.md file \
                         to hash against eval run {run_id:?}"
                    );
                    std::process::exit(2);
                };
                let current_sha = match std::fs::read(&skill_file) {
                    Ok(bytes) => primecortex_eval::skill_sha256(&bytes),
                    Err(e) => {
                        eprintln!(
                            "promotion refused: cannot read current SKILL.md {} ({e})",
                            skill_file.display()
                        );
                        std::process::exit(2);
                    }
                };
                match primecortex_eval::check_skill_promotion(record, &name, &current_sha) {
                    Ok(arm_b) => score = arm_b,
                    Err(e) => {
                        eprintln!("{e}");
                        std::process::exit(2);
                    }
                }
            }
            // Audit gate: a skill with high-severity prose-malware
            // findings (front-matter or body) is not promoted on a
            // claimed score alone — `--force` overrides explicitly.
            let findings = primecortex_skills::audit_document(&existing, &name);
            if primecortex_skills::has_high(&findings) && !force_promote {
                eprintln!(
                    "promotion refused: skill {name:?} has {} high-severity audit finding(s) \
                     (front-matter + body scan); fix the skill or pass --force",
                    findings
                        .iter()
                        .filter(|f| f.severity == primecortex_skills::AuditSeverity::High)
                        .count()
                );
                for f in findings
                    .iter()
                    .filter(|f| f.severity == primecortex_skills::AuditSeverity::High)
                {
                    eprintln!(
                        "{}:{}: [{}] {}: {}",
                        f.file,
                        f.line,
                        f.severity.as_str(),
                        f.pattern,
                        f.excerpt
                    );
                }
                std::process::exit(1);
            }
            let mut skill = existing.to_skill();
            let incumbent = skill.clone();
            let promoted =
                primecortex_skills::promote_if_better(&mut skill, Some(&incumbent), score);
            if !promoted {
                println!(
                    "not promoted: score {score:.2} does not clear threshold {:.2} (or does not beat the incumbent)",
                    primecortex_skills::PROMOTION_THRESHOLD
                );
                return Ok(());
            }
            let mut doc = existing.clone();
            doc.status = SkillStatus::Active;
            doc.eval_score = Some(score);
            match &verified_run {
                Some(run_id) => {
                    doc.unverified = false;
                    doc.extra.insert("eval_run".to_owned(), run_id.clone());
                }
                None => {
                    doc.unverified = true;
                }
            }
            reg.save(&root, &doc).map_err(|e| anyhow::anyhow!("{e}"))?;
            match &verified_run {
                Some(run_id) => {
                    println!("promoted {name} to active (score {score:.2}, eval run {run_id})")
                }
                None => println!(
                    "promoted {name} to active-unverified (score {score:.2}, --force-unverified bypass; no verified evidence)"
                ),
            }
            Ok(())
        }
        "show" => {
            let name = flags
                .common
                .positional
                .first()
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("usage: skills show <name>"))?;
            let reg = load_skills(&dir)?;
            let Some(doc) = reg.get(&name) else {
                eprintln!("skill {name:?} not found");
                std::process::exit(1);
            };
            print!("{}", render_skill_md(doc));
            Ok(())
        }
        "extract" => {
            // Usage: skills extract <name> [--text TEXT|--file PATH]
            // (transcript from stdin when neither is given).
            // Distills exactly ONE candidate skill from the
            // transcript and writes it INACTIVE (status candidate);
            // promotion stays eval-gated via `skills promote`.
            // No auto-activate, ever.
            let name = flags.common.positional.first().cloned().ok_or_else(|| {
                anyhow::anyhow!("usage: skills extract <name> [--text TEXT|--file PATH]")
            })?;
            if let Err(e) = primecortex_skills::validate_skill_name(&name) {
                eprintln!("{e} (no path separators, control characters or '..')");
                std::process::exit(2);
            }
            let transcript_text = if let Some(t) = &flags.cmd.text {
                t.clone()
            } else if let Some(f) = &flags.cmd.file {
                std::fs::read_to_string(f)
                    .map_err(|e| anyhow::anyhow!("read transcript {f}: {e}"))?
            } else {
                use std::io::Read as _;
                let mut buf = String::new();
                std::io::stdin()
                    .read_to_string(&mut buf)
                    .map_err(|e| anyhow::anyhow!("read transcript from stdin: {e}"))?;
                buf
            };
            let transcript = parse_transcript_text(&transcript_text);
            // Model-assisted distillation when a REAL provider is
            // configured for the reviewer role (routing config /
            // env-live). The fake wire (slug "fake") would only
            // echo scripted text as "instructions", so it maps to
            // the deterministic heuristic — the same fallback
            // extract_candidate_model_assisted uses internally on
            // empty/failed model replies.
            let reviewer = pick_provider_for_review(&flags);
            let provider = (reviewer.slug() != "fake").then_some(reviewer);
            let Some(skill) = primecortex_skills::extract_candidate_model_assisted(
                name.clone(),
                &transcript,
                provider.as_ref(),
                None,
            )
            .await
            else {
                eprintln!(
                    "could not extract a candidate: transcript needs at least one user \
                     message and one assistant message (role-tagged lines: [user]/[assistant])"
                );
                std::process::exit(1);
            };
            if skill.status != SkillStatus::Candidate {
                eprintln!(
                    "refusing to write non-candidate skill (status {:?})",
                    skill.status
                );
                std::process::exit(1);
            }
            let root = skills_dir(&dir);
            ensure_dir(&root)?;
            let mut reg = load_skills(&dir)?;
            // Never silently overwrite: an existing ACTIVE skill is a
            // hard refusal (choose another name or promote/update via
            // the gated paths); an existing candidate is overwritten
            // only with a loud warning naming the loss.
            if let Some(existing) = reg.get(&name) {
                if existing.status == SkillStatus::Active {
                    eprintln!(
                        "refusing to extract over ACTIVE skill {name:?}: \
                         extraction never overwrites an active skill \
                         (pick a new name, or update/promote the existing skill explicitly)"
                    );
                    std::process::exit(1);
                }
                eprintln!(
                    "warning: overwriting existing candidate skill {name:?} with a fresh extraction"
                );
            }
            let doc = primecortex_skills::SkillDocument::from_skill(&skill, Vec::new());
            let path = reg.save(&root, &doc).map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("candidate: {} (status: candidate, inactive)", skill.name);
            println!("id: {}", skill.name);
            println!("path: {}", path.display());
            println!(
                "promote with: primecortex eval bench --skill {} (live A/B bound to this SKILL.md), then primecortex skills promote {} --run <eval-run-id> (recorded eval run, >= {:.2}); or --score E --force-unverified for unverified",
                skill.name,
                skill.name,
                primecortex_skills::PROMOTION_THRESHOLD
            );
            Ok(())
        }
        "audit" => {
            // Usage: skills audit [<name>|all] [--context]
            // Heuristic prose-malware scan (primecortex-skills::audit):
            // SKILL.md bodies for one named skill or all installed
            // skills, plus cwd AGENTS.md/SOUL.md/CLAUDE.md with
            // --context. Exit 1 when any high finding exists, else 0.
            // This is a pattern linter, NOT an antivirus verdict.
            let target = flags
                .common
                .positional
                .first()
                .cloned()
                .unwrap_or_else(|| "all".to_owned());
            let root = skills_dir(&dir);
            let mut files: Vec<PathBuf> = Vec::new();
            if target == "all" {
                if root.is_dir() {
                    let mut entries: Vec<PathBuf> = Vec::new();
                    let read = std::fs::read_dir(&root)
                        .map_err(|e| anyhow::anyhow!("read skills dir {}: {e}", root.display()))?;
                    for entry in read {
                        entries.push(entry?.path());
                    }
                    entries.sort();
                    for path in entries {
                        if path.is_dir() {
                            let candidate = path.join("SKILL.md");
                            if candidate.is_file() {
                                files.push(candidate);
                            }
                        } else if path.extension().is_some_and(|x| x == "md") {
                            files.push(path);
                        }
                    }
                }
            } else {
                if let Err(e) = primecortex_skills::validate_skill_name(&target) {
                    eprintln!("{e}");
                    std::process::exit(2);
                }
                let folder = root.join(&target).join("SKILL.md");
                let flat = root.join(format!("{target}.md"));
                if folder.is_file() {
                    files.push(folder);
                } else if flat.is_file() {
                    files.push(flat);
                } else {
                    eprintln!("skill {target:?} not found under {}", root.display());
                    std::process::exit(1);
                }
            }
            let mut findings: Vec<primecortex_skills::AuditFinding> = Vec::new();
            for file in &files {
                findings.extend(
                    primecortex_skills::audit_skill_file(file)
                        .map_err(|e| anyhow::anyhow!("{e}"))?,
                );
            }
            let mut scanned = files.len();
            if flags.cmd.context {
                let workdir = PathBuf::from(cwd(&flags));
                for name in primecortex_skills::AUDIT_CONTEXT_FILES {
                    let candidate = workdir.join(name);
                    if candidate.is_file() {
                        scanned += 1;
                        findings.extend(
                            primecortex_skills::audit_text_file(&candidate)
                                .map_err(|e| anyhow::anyhow!("{e}"))?,
                        );
                    }
                }
            }
            println!(
                "skills audit: heuristic prose-malware scan \
                 (pattern linter, not an antivirus verdict)"
            );
            for finding in &findings {
                println!(
                    "{}:{}: [{}] {}: {}",
                    finding.file,
                    finding.line,
                    finding.severity.as_str(),
                    finding.pattern,
                    finding.excerpt
                );
            }
            let high = findings
                .iter()
                .filter(|f| f.severity == primecortex_skills::AuditSeverity::High)
                .count();
            let medium = findings
                .iter()
                .filter(|f| f.severity == primecortex_skills::AuditSeverity::Medium)
                .count();
            let low = findings
                .iter()
                .filter(|f| f.severity == primecortex_skills::AuditSeverity::Low)
                .count();
            println!(
                "scanned {scanned} file(s); findings: {} (high: {high}, medium: {medium}, low: {low})",
                findings.len()
            );
            if high > 0 {
                std::process::exit(1);
            }
            Ok(())
        }
        "catalog" => {
            for tpl in SkillRegistry::curated_catalog() {
                println!("{} — {}", tpl.name, tpl.description);
            }
            Ok(())
        }
        "create" => {
            let p = &flags.common.positional;
            if p.len() < 2 {
                eprintln!("usage: primecortex skills create <name> \"<description>\"");
                std::process::exit(2);
            }
            let root = skills_dir(&dir);
            ensure_dir(&root)?;
            let mut reg = load_skills(&dir)?;
            let desc = p[1..].join(" ");
            let body = format!("# {}\n\n{desc}\n", p[0]);
            let saved = reg
                .create_template(&root, &p[0], &desc, Vec::new(), &body)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("created candidate skill at {}", saved.display());
            Ok(())
        }
        "install" => {
            let Some(src) = flags.common.positional.first() else {
                eprintln!("usage: primecortex skills install <template-name|path-to-SKILL.md>");
                std::process::exit(2);
            };
            let root = skills_dir(&dir);
            ensure_dir(&root)?;
            let mut reg = load_skills(&dir)?;
            let src_path = Path::new(src);
            if src_path.exists() {
                let (doc, saved) = reg
                    .install_from_path(&root, src_path)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                println!("installed skill `{}` at {}", doc.name, saved.display());
            } else if let Some(tpl) = SkillRegistry::curated_catalog()
                .iter()
                .find(|t| t.name.eq_ignore_ascii_case(src))
            {
                let wtu = tpl.when_to_use.iter().map(|s| (*s).to_owned()).collect();
                let saved = reg
                    .create_template(&root, tpl.name, tpl.description, wtu, tpl.instructions)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                println!(
                    "installed curated skill `{}` as candidate at {}",
                    tpl.name,
                    saved.display()
                );
            } else {
                eprintln!("skill template or path `{src}` not found");
                std::process::exit(1);
            }
            Ok(())
        }
        "remove" => {
            let Some(name) = flags.common.positional.first() else {
                eprintln!("usage: primecortex skills remove <name>");
                std::process::exit(2);
            };
            let root = skills_dir(&dir);
            let mut reg = load_skills(&dir)?;
            let removed = reg
                .remove_from_disk(&root, name)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "{}",
                if removed {
                    format!("removed skill `{name}`")
                } else {
                    format!("skill `{name}` not found")
                }
            );
            Ok(())
        }
        other => {
            eprintln!(
                "unknown skills subcommand: {other}\nusage: primecortex skills list|catalog|install <name|path>|create <name> \"<desc>\"|remove <name>|select \"<prompt>\"|promote <name> --run <eval-run-id> [--force]|show <name>|extract <name> [--text TEXT|--file PATH]|audit [<name>|all] [--context]"
            );
            std::process::exit(2);
        }
    }
}

/// Parse a plain-text transcript for `skills extract`: role-tagged
/// lines (`[user] ...`, `user: ...`, `### assistant ...`) start a
/// new message; other lines continue the current one. Text before
/// the first marker becomes a user message. No markers at all =
/// one user message (extraction then honestly refuses: a
/// candidate needs a user instruction AND assistant progress).
pub(crate) fn parse_transcript_text(text: &str) -> Vec<Message> {
    fn role_of(tag: &str) -> Option<Role> {
        match tag
            .trim()
            .trim_matches('#')
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "user" => Some(Role::User),
            "assistant" => Some(Role::Assistant),
            "system" => Some(Role::System),
            "tool" => Some(Role::Tool),
            _ => None,
        }
    }
    fn marker_role(line: &str) -> Option<(Role, &str)> {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix('[') {
            if let Some((tag, body)) = rest.split_once(']')
                && let Some(role) = role_of(tag)
            {
                return Some((role, body));
            }
            return None;
        }
        if let Some(rest) = trimmed.strip_prefix("###") {
            let rest = rest.trim_start();
            let tag: String = rest.chars().take_while(|c| c.is_alphanumeric()).collect();
            if let Some(role) = role_of(&tag) {
                // SAFETY-UTF8: `tag` is a prefix built from `rest` chars;
                // `strip_prefix` is boundary-safe (was `&rest[tag.len()..]`,
                // which miscounts multi-byte alphanumerics).
                let body = rest.strip_prefix(&tag).unwrap_or("");
                return Some((role, body));
            }
            return None;
        }
        for prefix in ["user", "assistant", "system", "tool"] {
            if let Some(rest) = trimmed.strip_prefix(prefix)
                && (rest.is_empty() || rest.starts_with(':') || rest.starts_with(' '))
                && let Some(role) = role_of(prefix)
            {
                return Some((role, rest.trim_start_matches([':', ' '])));
            }
        }
        None
    }
    let mut messages: Vec<Message> = Vec::new();
    let push_line = |messages: &mut Vec<Message>, role: Role, body: &str| {
        let body = body.trim();
        match messages.last_mut() {
            Some(last) if last.role == role => {
                if let Some(ContentPart::Text { text }) = last.content.last_mut()
                    && !body.is_empty()
                {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(body);
                }
            }
            _ => messages.push(Message {
                role,
                content: if body.is_empty() {
                    Vec::new()
                } else {
                    vec![ContentPart::Text {
                        text: body.to_owned(),
                    }]
                },
            }),
        }
    };
    for line in text.lines() {
        match marker_role(line) {
            Some((role, body)) => push_line(&mut messages, role, body),
            None => {
                if line.trim().is_empty() && messages.is_empty() {
                    continue;
                }
                // Continuation of the current message; preamble
                // before any marker becomes a user message.
                let role = messages.last().map_or(Role::User, |m| m.role);
                push_line(&mut messages, role, line);
            }
        }
    }
    messages
}

pub(crate) fn status_label(status: SkillStatus) -> &'static str {
    match status {
        SkillStatus::Active => "active",
        SkillStatus::Candidate => "candidate",
        SkillStatus::Archived => "archived",
    }
}

pub(crate) fn scan_score(args: &[String]) -> Option<f32> {
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if (a == "--score" || a == "--eval-score") && i + 1 < args.len() {
            return args[i + 1].parse().ok();
        }
        if let Some(v) = a
            .strip_prefix("--score=")
            .or_else(|| a.strip_prefix("--eval-score="))
        {
            return v.parse().ok();
        }
        i += 1;
    }
    None
}
