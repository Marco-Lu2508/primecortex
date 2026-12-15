//! `harness` subcommand: continual harness CRUD over the unified stores.

use super::*;


// ---------------------------------------------------------------------------
// harness / refine commands (wave 6.5: continual harness + /refine)
// ---------------------------------------------------------------------------

/// Print the unified skill-store + legacy-migration status. Legacy
/// skills are migrated into `<data>/skills` on harness open; anything
/// that could not migrate (name conflicts) is reported here instead
/// of being silently invisible — the legacy files stay on disk.
pub(crate) fn print_skill_store_report(harness: &primecortex_core::HarnessState) {
    let report = harness.skill_store_report();
    println!(
        "skills store: {} (unified; legacy: {})",
        report.unified_dir.display(),
        report.legacy_dir.display()
    );
    if !report.migrated.is_empty() {
        println!(
            "skills store: migrated {} legacy skill(s) on open: {}",
            report.migrated.len(),
            report.migrated.join(", ")
        );
    }
    if !report.legacy_conflicts.is_empty() {
        println!(
            "skills store: {} legacy skill(s) NOT migrated (name exists in unified store; \
             legacy files left in {}): {}",
            report.legacy_conflicts.len(),
            report.legacy_dir.display(),
            report.legacy_conflicts.join(", ")
        );
    }
}


/// `primecortex harness list|show <kind> [key]|rollback <audit-id>|audit`
///
/// Views/edits the continual-harness state in `<data-dir>/harness/`
/// (prompt notes ρ, memory M, skills K, subagent specs G) through the
/// audited CRUD surface of `primecortex-core::HarnessState`. The base
/// prompt (ρ₀) is shown read-only; every mutation path refuses it.
/// `rollback <id>` restores the state recorded in that audit entry.
pub(crate) fn cmd_harness(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    let harness =
        primecortex_core::HarnessState::open(&dir).map_err(|e| anyhow::anyhow!("harness: {e}"))?;
    match sub {
        "list" => {
            println!(
                "base_prompt (ρ₀, immutable): {}",
                harness
                    .base_prompt()
                    .map_err(|e| anyhow::anyhow!("harness: {e}"))?
                    .replace('\n', " ")
            );
            let notes = harness
                .list_prompt_notes()
                .map_err(|e| anyhow::anyhow!("harness: {e}"))?;
            println!("prompt_notes ({}): {}", notes.len(), notes.join(", "));
            let memory = harness
                .list_memory()
                .map_err(|e| anyhow::anyhow!("harness: {e}"))?;
            let keys: Vec<String> = memory.keys().cloned().collect();
            println!("memory ({}): {}", keys.len(), keys.join(", "));
            let skills = harness
                .list_skills()
                .map_err(|e| anyhow::anyhow!("harness: {e}"))?;
            println!("skills ({}): {}", skills.len(), skills.join(", "));
            print_skill_store_report(&harness);
            let subs = harness
                .list_subagents()
                .map_err(|e| anyhow::anyhow!("harness: {e}"))?;
            let labels: Vec<String> = subs.keys().cloned().collect();
            println!("subagents ({}): {}", labels.len(), labels.join(", "));
            println!("(state: {})", harness.root().display());
            Ok(())
        }
        "show" => {
            let kind_text = flags.positional.first().cloned().ok_or_else(|| {
                anyhow::anyhow!(
                    "usage: harness show <prompt_notes|memory|skills|subagents|base_prompt> [key]"
                )
            })?;
            let kind = primecortex_core::ComponentKind::parse(&kind_text).ok_or_else(|| {
                anyhow::anyhow!("harness show: unknown kind {kind_text:?} (expected prompt_notes|memory|skills|subagents|base_prompt)")
            })?;
            if kind == primecortex_core::ComponentKind::BasePrompt {
                println!(
                    "{}",
                    harness
                        .base_prompt()
                        .map_err(|e| anyhow::anyhow!("harness: {e}"))?
                );
                return Ok(());
            }
            let key = flags
                .positional
                .get(1)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("usage: harness show {kind_text} <key>"))?;
            match harness
                .read(kind, &key)
                .map_err(|e| anyhow::anyhow!("harness: {e}"))?
            {
                Some(value) => println!("{value}"),
                None => {
                    println!("(no {} entry {key:?})", kind.as_str());
                }
            }
            if kind == primecortex_core::ComponentKind::Skills {
                print_skill_store_report(&harness);
            }
            Ok(())
        }
        "rollback" => {
            let id = flags
                .positional
                .first()
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("usage: harness rollback <audit-id>"))?;
            let entry = harness
                .rollback(&id, "cli:harness-rollback")
                .map_err(|e| anyhow::anyhow!("harness rollback: {e}"))?;
            println!(
                "rolled back {} ({} {} {}): {}",
                entry.id,
                entry.kind.as_str(),
                entry.op.as_str(),
                entry.key,
                entry.outcome
            );
            Ok(())
        }
        "audit" => {
            let log = harness
                .audit_log()
                .map_err(|e| anyhow::anyhow!("harness: {e}"))?;
            if log.is_empty() {
                println!("(audit log empty — no harness mutations yet)");
                return Ok(());
            }
            for entry in &log {
                println!(
                    "#{} {} {} {} {} trigger={} outcome={} at {}",
                    entry.id,
                    entry.kind.as_str(),
                    entry.op.as_str(),
                    entry.key,
                    entry.timestamp,
                    entry.trigger,
                    entry.outcome,
                    entry.timestamp
                );
            }
            Ok(())
        }
        other => {
            eprintln!(
                "unknown harness subcommand: {other}\nusage: primecortex harness list|show <kind> [key]|rollback <audit-id>|audit"
            );
            std::process::exit(2);
        }
    }
}
