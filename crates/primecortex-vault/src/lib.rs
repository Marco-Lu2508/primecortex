//! `primecortex-vault`: Pure-Rust embedded knowledge database (content-addressed
//! SHA-256 blobs + WAL + BM25 + 1-hop Knowledge Graph — **zero SQLite**) paired
//! with a pure-Rust content-addressed versioning engine (`VaultVcs`) that can
//! run standalone or sync seamlessly with any real Git remote across multiple
//! Docker containers.

pub mod db;
pub mod team_sync;
pub mod tools;
pub mod vcs;

pub use db::{GraphEdge, RustVaultDb, SearchHit, VaultDoc};
pub use team_sync::{
    MAX_CLOCK_SKEW_SECS, PeerIdentity, PeerTargetToken, PeerToken, TeamKnowledgeEntry,
    TeamKnowledgeStatus, TeamRecallTool, TeamShareTool, TeamSyncConfig, TeamSyncReport,
    TeamSyncStatus, TeamSyncStore, TeamSyncTool, compute_entry_hash, parse_peer_tokens_env,
    scan_for_secrets,
};
pub use tools::{
    SharedVault, VaultHistoryTool, VaultNoteTool, VaultRollbackTool, VaultSearchTool, VaultSyncTool,
};
pub use vcs::{
    GitSyncReport, VaultCommit, VaultDiff, VaultVcs, git_sync_allowlisted, is_valid_object_id,
    validate_tree_path,
};

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_tools::{ToolContext, ToolRegistry};
    use primecortex_types::ToolCall;

    #[test]
    fn pure_rust_db_bm25_graph_and_vcs_rollback_work_without_sqlite_or_git() {
        let dir = std::env::temp_dir().join(format!("pc-vault-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let mut db = RustVaultDb::open(&dir).expect("open db");
        let vcs = VaultVcs::open(&dir).expect("open vcs");

        db.put_note(
            "notes/infra/fleet.md",
            "Server Fleet",
            "infra",
            "# Server Fleet\nNode app-01 runs Docker, PostgreSQL, and WireGuard VPN.",
            vec!["docker".into(), "infra".into()],
            "container-a",
        )
        .expect("put v1");
        db.add_edge("app-01", "runs", "postgresql").expect("edge");
        let c1 = vcs.commit("container-a", "initial infra note").expect("c1");

        db.put_note(
            "notes/infra/fleet.md",
            "Server Fleet",
            "infra",
            "# Server Fleet\nNode app-01 migrated to Podman.",
            vec!["podman".into()],
            "container-b",
        )
        .expect("put v2");
        let c2 = vcs.commit("container-b", "update to podman").expect("c2");

        // Pure-Rust BM25 + 1-hop graph recall.
        let hits = db.search("app-01 podman", Some("infra"), 5);
        assert_eq!(hits.len(), 1);
        assert!(hits[0].doc.body.contains("Podman"));
        assert!(hits[0].related_edges.iter().any(|e| e.to == "postgresql"));

        // Pure-Rust diff + rollback without external git binary.
        let diff = vcs.diff(&c1.sha, &c2.sha).expect("diff");
        assert_eq!(diff.modified, vec!["notes/infra/fleet.md"]);

        vcs.rollback(&c1.sha).expect("rollback");
        let restored = std::fs::read_to_string(dir.join("notes/infra/fleet.md")).expect("read");
        assert!(restored.contains("PostgreSQL"));

        // WAL replay survives fresh open.
        let reopened = RustVaultDb::open(&dir).expect("reopen");
        assert!(reopened.doc_count() >= 1);
        assert_eq!(reopened.edge_count(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn vault_tools_roundtrip_via_tool_registry() {
        let dir = std::env::temp_dir().join(format!("pc-vault-tools-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let vault = SharedVault::open(dir.clone(), "agent-1").expect("vault");
        let mut reg = ToolRegistry::new();
        vault.register_tools(&mut reg);
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s1".into(),
        };
        let wrote = reg
            .dispatch(
                &ctx,
                &ToolCall {
                    id: "1".into(),
                    name: "vault.note".into(),
                    arguments: serde_json::json!({
                        "key": "notes/infra/dns.md",
                        "category": "infra",
                        "body": "# Internal DNS\nPrimary resolver listens on port 53.",
                        "edges": [{"from": "dns", "relation": "listens_on", "to": "port-53"}]
                    }),
                },
            )
            .await
            .expect("note");
        assert_eq!(wrote.content["saved"], true);

        let found = reg
            .dispatch(
                &ctx,
                &ToolCall {
                    id: "2".into(),
                    name: "vault.search".into(),
                    arguments: serde_json::json!({ "query": "resolver dns" }),
                },
            )
            .await
            .expect("search");
        assert_eq!(found.content["count"], 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
