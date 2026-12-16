//! Session resolution for `run --session`/`--continue` (W6 T49):
//! the REPL restore path (`SessionStore::resume`) loads the
//! continued session; unknown ids are loud errors.

use super::*;

/// Resolve the session a `run` invocation continues (W6 T49):
/// an explicit `--session <id>` wins, then `--continue` (newest
/// session for `run_cwd`), else a fresh draft. The returned
/// history is the REPL restore path (`store.resume`), so
/// compaction/truncation and token budgets apply to it exactly as
/// in an interactive resume. Unknown ids and an empty store are
/// loud errors naming the flag — never a silent fresh session
/// (the old `run --session` behaviour probed as three distinct
/// ids for three invocations). `provider`/`run_cwd` seed only the
/// fresh draft.
pub(crate) fn resolve_run_session(
    store: &SessionStore,
    requested: Option<&str>,
    continue_latest: bool,
    run_cwd: &str,
    fresh_provider: &Arc<dyn Provider>,
) -> anyhow::Result<(Session, Vec<Message>)> {
    if let Some(text) = requested {
        let id = parse_session_id(text).map_err(|e| anyhow::anyhow!("--session: {e}"))?;
        return match store.resume(id) {
            Ok(found) => Ok(found),
            Err(e) => Err(anyhow::anyhow!(
                "--session {id}: no such session ({e}); run `sessions list` for ids, \
                 or omit --session to start a fresh one"
            )),
        };
    }
    if continue_latest {
        let newest = store
            .list()
            .map_err(|e| anyhow::anyhow!("--continue: {e}"))?
            .into_iter()
            .find(|s| s.cwd == run_cwd);
        return match newest {
            Some(candidate) => store
                .resume(candidate.id)
                .map_err(|e| anyhow::anyhow!("--continue: {e}")),
            None => Err(anyhow::anyhow!(
                "--continue: no session for cwd {run_cwd:?} in this data dir; \
                 run without --continue to start a fresh session"
            )),
        };
    }
    Ok((new_session(fresh_provider, run_cwd), Vec::new()))
}
