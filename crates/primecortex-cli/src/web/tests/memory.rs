//! Memory, skills, schedules, and rules endpoint tests.

use super::*;

#[tokio::test]
async fn memory_skills_schedules_and_rules_endpoints() {
    let tmp = std::env::temp_dir().join(format!("pc-web-ms-{}", uuid::Uuid::new_v4()));
    let skills_root = tmp.join("skills");
    std::fs::create_dir_all(&skills_root).unwrap();
    let store = Arc::new(SessionStore::in_memory().expect("store"));
    let provider = Arc::new(primecortex_provider::fake::FakeProvider::text_only("ok"));
    let tools = Arc::new(ToolRegistry::new());
    let runner = Arc::new(AgentTurnRunner::new(provider, tools, Default::default()));
    let mem = Arc::new(std::sync::Mutex::new(
        primecortex_memory::MemoryStore::in_memory().unwrap(),
    ));
    let sched = Arc::new(primecortex_orchestrate::JobRegistry::in_memory());
    let state = Arc::new(
        WebState::new(store, runner, "fake", "m", None, tmp.display().to_string())
            .with_data_dir(tmp.clone())
            .with_memory(mem)
            .with_skills_dir(skills_root)
            .with_schedules(sched),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        axum::serve(listener, router(state)).await.unwrap();
    });
    let base = format!("http://{addr}");
    let client = reqwest::Client::new();

    let mem_add: serde_json::Value = client
        .post(format!("{base}/api/memory"))
        .json(&serde_json::json!({"text": "Rust workspace rule", "kind": "fact"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mem_id = mem_add["id"].as_str().unwrap().to_owned();
    let mem_list: serde_json::Value = client
        .get(format!("{base}/api/memory?q=Rust"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(mem_list["memories"].as_array().unwrap().len(), 1);
    let _ = client
        .delete(format!("{base}/api/memory/{mem_id}"))
        .send()
        .await
        .unwrap();

    let skill_md =
        "---\nname: web-skill\ndescription: Test skill\n---\nAlways run cargo test.\n";
    let skill_save = client
        .post(format!("{base}/api/skills"))
        .json(&serde_json::json!({"raw": skill_md}))
        .send()
        .await
        .unwrap();
    assert_eq!(skill_save.status(), 201);
    let skills_list: serde_json::Value = client
        .get(format!("{base}/api/skills"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(skills_list["skills"][0]["name"], "web-skill");

    let sched_add: serde_json::Value = client
        .post(format!("{base}/api/schedules"))
        .json(&serde_json::json!({"label": "nightly", "expression": "0 0 * * * *", "prompt": "check"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sched_id = sched_add["id"].as_str().unwrap().to_owned();
    let tog: serde_json::Value = client
        .post(format!("{base}/api/schedules/{sched_id}/toggle"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(tog["paused"], true);

    let rules_save = client
        .post(format!("{base}/api/rules"))
        .json(&serde_json::json!({"rules": [{"tool": "shell.run", "pattern": "cargo test*", "action": "allow"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(rules_save.status(), 200);
    let rules_get: serde_json::Value = client
        .get(format!("{base}/api/rules"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(rules_get["rules"].as_array().unwrap().len(), 1);

    srv.abort();
    let _ = std::fs::remove_dir_all(&tmp);
}
