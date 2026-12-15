//! `rollback` subcommand: list/restore filesystem checkpoints.

use super::*;


/// `primecortex rollback [--session ID] [--latest|<checkpoint-id>] [--cwd DIR]`
/// — restore a checkpoint: list with no id + no such session prints
/// them; `--latest` restores the newest; an explicit id restores it.
/// Without `--session`, the most recent session with checkpoints in
/// cwd is used (honest error when there are none).
pub(crate) async fn cmd_rollback(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let cwd = cwd(&flags);
    let store = primecortex_core::CheckpointStore::new(&cwd);
    let session_id = flags
        .session
        .clone()
        .or_else(|| flags.positional.first().filter(|_| !flags.latest).cloned());
    // `--latest` without a session: newest checkpoint across sessions.
    if flags.latest && flags.session.is_none() {
        let root = Path::new(&cwd).join(primecortex_core::CHECKPOINT_ROOT);
        let newest = newest_checkpoint(&store, &root);
        return match newest {
            Some((session, id)) => {
                let m = store
                    .restore(&session, &id)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                println!(
                    "rolled back session {session} checkpoint {} ({} entries)",
                    m.id,
                    m.entries.len()
                );
                Ok(())
            }
            None => {
                eprintln!("no checkpoints found under {}", root.display());
                std::process::exit(1);
            }
        };
    }
    let Some(session) = session_id else {
        // List mode.
        let root = Path::new(&cwd).join(primecortex_core::CHECKPOINT_ROOT);
        if !root.is_dir() {
            println!("no checkpoints yet ({} does not exist)", root.display());
            return Ok(());
        }
        let mut printed = false;
        if let Ok(read) = std::fs::read_dir(&root) {
            for entry in read.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if let Ok(list) = store.list(&name) {
                    for m in &list {
                        println!(
                            "{} {} {} entries={}",
                            name,
                            m.id,
                            fmt_ts(m.created_at),
                            m.entries.len()
                        );
                        printed = true;
                    }
                }
            }
        }
        if !printed {
            println!("no checkpoints yet ({} is empty)", root.display());
        }
        return Ok(());
    };
    let id = if flags.latest {
        store
            .latest(&session)
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .map(|m| m.id)
            .ok_or_else(|| anyhow::anyhow!("no checkpoints for session {session}"))?
    } else {
        flags
            .positional
            .iter()
            .find(|p| **p != session)
            .cloned()
            .unwrap_or_default()
    };
    if id.is_empty() {
        // `rollback <session>` without id/`--latest` lists that session.
        let list = store.list(&session).map_err(|e| anyhow::anyhow!("{e}"))?;
        if list.is_empty() {
            println!("no checkpoints for session {session}");
        } else {
            for m in &list {
                println!(
                    "{} {} {} entries={}",
                    session,
                    m.id,
                    fmt_ts(m.created_at),
                    m.entries.len()
                );
            }
        }
        return Ok(());
    }
    let m = store
        .restore(&session, &id)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    println!(
        "rolled back session {session} checkpoint {} ({} entries)",
        m.id,
        m.entries.len()
    );
    Ok(())
}


pub(crate) fn newest_checkpoint(
    store: &primecortex_core::CheckpointStore,
    root: &Path,
) -> Option<(String, String)> {
    let read = std::fs::read_dir(root).ok()?;
    let mut best: Option<(i64, String, String)> = None;
    for entry in read.flatten() {
        let session = entry.file_name().to_string_lossy().into_owned();
        if let Ok(list) = store.list(&session) {
            for m in list {
                let better = match &best {
                    None => true,
                    Some((ts, _, _)) => m.created_at >= *ts,
                };
                if better {
                    best = Some((m.created_at, session.clone(), m.id.clone()));
                }
            }
        }
    }
    best.map(|(_, s, i)| (s, i))
}
