//! `sessions purge <id> --with-ledger` (E5, T40-C): the explicit
//! counterpart to `sessions delete`, which retains ledger rows
//! for the audit chain by default. Purging deletes the session
//! (when present) and then deliberately removes its ledger rows.

use primecortex_core::session_store::SessionStore;
use primecortex_types::{PrimeCortexError, SessionId};

/// Usage-error text for a bare `sessions purge <id>`.
pub(crate) const PURGE_USAGE: &str = "usage: sessions purge <id> --with-ledger (delete retains ledger rows for audit; purge removes them deliberately)";

/// Run one purge. Without `--with-ledger` this is a usage error
/// (never a silent delete). With it: delete the session when
/// present, then purge its ledger rows; returns a one-line
/// report. Idempotent: purging an absent session with no rows
/// reports zeros.
pub(crate) fn purge_session(
    store: &SessionStore,
    id: SessionId,
    with_ledger: bool,
) -> anyhow::Result<String> {
    if !with_ledger {
        anyhow::bail!("{PURGE_USAGE}");
    }
    let existed = match store.delete(id) {
        Ok(()) => true,
        Err(PrimeCortexError::NotFound(_)) => false,
        Err(e) => return Err(anyhow::anyhow!("delete session {id}: {e}")),
    };
    let removed = store
        .purge_ledger(id)
        .map_err(|e| anyhow::anyhow!("purge ledger for {id}: {e}"))?;
    Ok(format!(
        "purged {id}: session {}; ledger rows removed: {removed}",
        if existed { "deleted" } else { "already absent" }
    ))
}

/// CLI entry for the `purge` arm of `cmd_sessions`.
pub(crate) fn cmd_sessions_purge(
    store: &SessionStore,
    id: SessionId,
    with_ledger: bool,
) -> anyhow::Result<()> {
    if !with_ledger {
        eprintln!("{PURGE_USAGE}");
        std::process::exit(2);
    }
    println!("{}", purge_session(store, id, with_ledger)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_types::Message;

    #[test]
    fn purge_requires_with_ledger_flag_and_removes_rows() {
        let store = SessionStore::in_memory().expect("store");
        let session = primecortex_types::Session::new_draft("fake", "m", "/tmp");
        let sid = session.id.to_string();
        store.save(&session, &[Message::user("hi")]).expect("save");
        store
            .ledger_begin(&sid, 1, &format!("{sid}:1:0"), "shell.run", "abc")
            .expect("ledger begin");
        // Without the flag: refusal, nothing deleted.
        let err = purge_session(&store, session.id, false).expect_err("must refuse");
        assert!(err.to_string().contains("--with-ledger"), "{err}");
        assert!(
            store.load(session.id).is_ok(),
            "session must survive refusal"
        );
        // With the flag: session and ledger rows gone.
        let report = purge_session(&store, session.id, true).expect("purge");
        assert!(report.contains("ledger rows removed: 1"), "{report}");
        assert!(store.load(session.id).is_err(), "session deleted");
        assert_eq!(
            store.purge_ledger(session.id).expect("re-purge"),
            0,
            "ledger rows really gone (idempotent re-purge)"
        );
        // Purging an already-absent session still works.
        let again = purge_session(&store, session.id, true).expect("purge absent");
        assert!(again.contains("already absent"), "{again}");
    }
}
