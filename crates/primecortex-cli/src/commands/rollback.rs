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
    // CLI-25: `--latest` restores the newest checkpoint — a positional
    // alongside it is ambiguous (it used to be silently ignored), and
    // more than one positional is never meaningful here.
    if flags.cmd.latest && !flags.common.positional.is_empty() {
        exit_usage(
            "usage: primecortex rollback [--session ID] [--latest] [--cwd DIR] \
             (a positional checkpoint id cannot be combined with --latest)",
        );
    }
    if flags.common.positional.len() > 1 {
        exit_usage(
            "usage: primecortex rollback [--session ID] [--latest|<checkpoint-id>] [--cwd DIR]",
        );
    }
    // CLI-25: a lone positional without `--session` is a checkpoint
    // id, resolved across sessions (the advertised
    // `[--latest|<checkpoint-id>]` form). Only when no checkpoint
    // matches does it fall back to the historical session-list form.
    if flags.cmd.session.is_none() && !flags.cmd.latest && flags.common.positional.len() == 1 {
        let root = Path::new(&cwd).join(primecortex_core::CHECKPOINT_ROOT);
        if let Some((session, id)) = find_checkpoint(&store, &root, &flags.common.positional[0]) {
            let m = store
                .restore(&session, &id)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "rolled back session {session} checkpoint {} ({} entries)",
                m.id,
                m.entries.len()
            );
            return Ok(());
        }
    }
    let session_id = flags.cmd.session.clone().or_else(|| {
        flags
            .common
            .positional
            .first()
            .filter(|_| !flags.cmd.latest)
            .cloned()
    });
    // `--latest` without a session: newest checkpoint across sessions.
    if flags.cmd.latest && flags.cmd.session.is_none() {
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
    let id = if flags.cmd.latest {
        store
            .latest(&session)
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .map(|m| m.id)
            .ok_or_else(|| anyhow::anyhow!("no checkpoints for session {session}"))?
    } else {
        flags
            .common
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

/// Find a checkpoint id across all sessions under `root` (CLI-25).
/// Deterministic: matches are considered in sorted `(session, id)`
/// order and the first wins when several sessions share an id.
pub(crate) fn find_checkpoint(
    store: &primecortex_core::CheckpointStore,
    root: &Path,
    wanted: &str,
) -> Option<(String, String)> {
    let read = std::fs::read_dir(root).ok()?;
    let mut sessions: Vec<String> = read
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    sessions.sort();
    for session in sessions {
        if let Ok(list) = store.list(&session) {
            let mut ids: Vec<String> = list
                .into_iter()
                .filter(|m| m.id == wanted)
                .map(|m| m.id)
                .collect();
            ids.sort();
            if let Some(id) = ids.into_iter().next() {
                return Some((session, id));
            }
        }
    }
    None
}

/// Newest checkpoint across sessions under `root` (CLI-26):
/// maximal by `(created_at, session id, checkpoint id)` — the
/// tie-break is a total lexicographic order, so equal-second
/// timestamps resolve deterministically regardless of `read_dir`
/// order (documented behaviour for `--latest` across sessions).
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
                let candidate = (m.created_at, session.clone(), m.id.clone());
                let better = match &best {
                    None => true,
                    Some(current) => candidate > *current,
                };
                if better {
                    best = Some(candidate);
                }
            }
        }
    }
    best.map(|(_, s, i)| (s, i))
}

#[cfg(test)]
mod rollback_resolution_tests {
    use super::{find_checkpoint, newest_checkpoint};
    use primecortex_core::CheckpointStore;
    use std::path::PathBuf;

    fn seeded(tag: &str) -> (PathBuf, PathBuf, Vec<(String, String, i64)>) {
        let root =
            std::env::temp_dir().join(format!("pc-cli25-{tag}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).expect("mkdir");
        std::fs::write(root.join("note.txt"), "v1").expect("seed file");
        let store = CheckpointStore::new(&root);
        let mut made = Vec::new();
        for session in ["s-a", "s-b"] {
            let m = store
                .snapshot(session, "test-tool", &["note.txt".to_owned()])
                .expect("snapshot");
            made.push((session.to_owned(), m.id, m.created_at));
        }
        let ck_root = root.join(primecortex_core::CHECKPOINT_ROOT);
        (root, ck_root, made)
    }

    /// CLI-26: equal timestamps (same-second snapshots) still pick
    /// the documented `(created_at, session, id)` maximum — twice
    /// the same answer, independent of directory order.
    #[test]
    fn newest_checkpoint_tie_breaks_deterministically() {
        let (root, ck_root, made) = seeded("newest");
        let store = CheckpointStore::new(&root);
        let expected = made
            .iter()
            .max_by(|a, b| (a.2, &a.0, &a.1).cmp(&(b.2, &b.0, &b.1)))
            .expect("one checkpoint")
            .clone();
        let first = newest_checkpoint(&store, &ck_root).expect("newest");
        let second = newest_checkpoint(&store, &ck_root).expect("newest again");
        assert_eq!(first, second);
        assert_eq!(first, (expected.0, expected.1));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// CLI-25: a lone checkpoint id resolves across sessions.
    #[test]
    fn find_checkpoint_resolves_across_sessions() {
        let (root, ck_root, made) = seeded("find");
        let store = CheckpointStore::new(&root);
        let (session, id, _ts) = &made[1];
        assert_eq!(
            find_checkpoint(&store, &ck_root, id),
            Some((session.clone(), id.clone()))
        );
        assert_eq!(find_checkpoint(&store, &ck_root, "no-such-id"), None);
        let _ = std::fs::remove_dir_all(&root);
    }
}
