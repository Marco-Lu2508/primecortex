//! stdio transport: newline-delimited JSON-RPC over stdin/stdout.
//!
//! Dirigent spawns `primecortex acp` with piped stdio and speaks ACP
//! v1 to it. Rules enforced here:
//! - stdout carries ONLY JSON-RPC frames (one per line). Logs go to
//!   stderr (the CLI wires `tracing` to stderr in ACP mode).
//! - Outbound frames travel over an mpsc channel consumed by one
//!   writer task (`write_all` + flush per frame), so the synchronous
//!   wire callback in the server never blocks on I/O.
//! - Requests (`id` + `method`) are dispatched to
//!   [`AcpServer::handle`] on spawned tasks, so a `session/cancel`
//!   notification (or a permission answer) is served while a prompt
//!   turn runs. Notifications are handled inline.
//! - Responses to agent→client requests (`session/request_permission`,
//!   id present, no method) resolve the permission waiter.
//! - Unparseable lines answer `-32700` (parse error) with `id: null`;
//!   the transport keeps running.
//! - EOF on stdin closes the writer channel; in-flight turns are
//!   dropped when the process exits.

use crate::server::{AcpServer, PARSE_ERROR, WireWriter};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

/// Serve `server` over the process stdin/stdout until stdin EOF.
///
/// # Errors
/// Returns an I/O error only when reading stdin or writing a response
/// frame fails; per-line parse errors are answered in-band and do not
/// end the loop.
pub async fn serve_stdio(server: Arc<AcpServer>) -> std::io::Result<()> {
    serve_stdio_over(server, tokio::io::stdin(), tokio::io::stdout()).await
}

/// Serve `server` over arbitrary byte streams (tests use in-memory pipes).
///
/// # Errors
/// Same contract as [`serve_stdio`].
pub async fn serve_stdio_over<R, W>(
    server: Arc<AcpServer>,
    reader: R,
    writer: W,
) -> std::io::Result<()>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let frame_writer: WireWriter = Arc::new(move |frame| {
        if let Ok(line) = serde_json::to_string(&frame) {
            let _ = tx.send(line);
        }
    });
    server.set_wire_writer(Arc::clone(&frame_writer));

    let mut writer = writer;
    let writer_task = tokio::spawn(async move {
        while let Some(mut line) = rx.recv().await {
            if !line.ends_with('\n') {
                line.push('\n');
            }
            if writer.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if writer.flush().await.is_err() {
                break;
            }
        }
    });

    let mut lines = BufReader::new(reader).lines();
    let mut read_error: Option<std::io::Error> = None;
    loop {
        match lines.next_line().await {
            Ok(Some(line)) => {
                if line.trim().is_empty() {
                    continue;
                }
                let value: serde_json::Value = match serde_json::from_str(&line) {
                    Ok(value) => value,
                    Err(_) => {
                        frame_writer(serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": null,
                            "error": {"code": PARSE_ERROR, "message": "parse error"},
                        }));
                        continue;
                    }
                };
                let has_id = value.get("id").is_some();
                let has_method = value.get("method").is_some();
                if has_id && has_method {
                    let srv = Arc::clone(&server);
                    let respond: WireWriter = frame_writer.clone();
                    tokio::spawn(async move {
                        let response = srv.handle(&value).await;
                        respond(response);
                    });
                } else if has_method {
                    server.handle_notification(&value).await;
                } else if has_id {
                    // Response to an agent→client request (permission answer).
                    server.resolve_wire_response(&value);
                }
                // Frames with neither id nor method are ignored.
            }
            Ok(None) => break,
            Err(e) => {
                read_error = Some(e);
                break;
            }
        }
    }
    // Drop every writer clone so the writer task sees EOF once
    // in-flight sends drain. A still-running turn may hold a clone via
    // a spawned request task; bound the wait and abort instead of
    // hanging the process shutdown.
    server.clear_wire_writer();
    drop(frame_writer);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), writer_task).await;
    match read_error {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_core::AgentConfig;
    use primecortex_provider::fake::FakeProvider;
    use primecortex_tools::ToolRegistry;

    fn server() -> Arc<AcpServer> {
        Arc::new(AcpServer::new(
            Arc::new(FakeProvider::text_only("stdio hello")),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            "/tmp",
        ))
    }

    #[tokio::test]
    async fn handle_distinguishes_requests_notifications_and_responses() {
        let server = server();
        // Request round-trip in-process (transport classification is
        // exercised end-to-end by the CLI smoke test).
        let out = server
            .handle(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}))
            .await;
        assert_eq!(
            out.pointer("/result/agentInfo/name")
                .and_then(|v| v.as_str()),
            Some("PrimeCortex")
        );
        // Unknown permission response id resolves nothing.
        assert!(!server.resolve_wire_response(
            &serde_json::json!({"jsonrpc":"2.0","id":"pc-perm-999","result":{"outcome":{"outcome":"selected","optionId":"allow_once"}}}),
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn serve_stdio_permission_round_trip_over_pipes() {
        use primecortex_provider::ProviderEvent;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        /// One gated `shell.run` call, then plain text.
        struct ShellOnce(AtomicBool);
        #[async_trait::async_trait]
        impl primecortex_provider::Provider for ShellOnce {
            fn slug(&self) -> &str {
                "shell-once"
            }
            fn default_model(&self) -> &str {
                "shell-once-model"
            }
            async fn stream(
                &self,
                _req: primecortex_provider::CompletionRequest,
            ) -> primecortex_types::Result<
                std::pin::Pin<
                    Box<
                        dyn futures::Stream<Item = primecortex_types::Result<ProviderEvent>> + Send,
                    >,
                >,
            > {
                let mut events = Vec::new();
                if self.0.swap(true, Ordering::SeqCst) {
                    events.push(Ok(ProviderEvent::TextDelta("after".to_owned())));
                } else {
                    events.push(Ok(ProviderEvent::ToolCall(
                        primecortex_provider::ToolCallRequest {
                            id: "c1".to_owned(),
                            name: "shell.run".to_owned(),
                            arguments: serde_json::json!({"command": "true"}),
                        },
                    )));
                }
                events.push(Ok(ProviderEvent::Done {
                    finish_reason: "stop".to_owned(),
                    prompt_tokens: Some(1),
                    completion_tokens: Some(1),
                }));
                Ok(Box::pin(futures::stream::iter(events)))
            }
        }

        let mut reg = primecortex_tools::ToolRegistry::new();
        reg.register(Arc::new(primecortex_tools::builtins::ShellRunTool));
        let server = Arc::new(AcpServer::new(
            Arc::new(ShellOnce(AtomicBool::new(false))),
            Arc::new(reg),
            AgentConfig::default(),
            "/tmp",
        ));
        let (client_read_end, server_write_end) = tokio::io::duplex(64 * 1024);
        let (server_read_end, mut client_write_end) = tokio::io::duplex(64 * 1024);
        let run_server = {
            let srv = Arc::clone(&server);
            tokio::spawn(
                async move { serve_stdio_over(srv, server_read_end, server_write_end).await },
            )
        };
        let mut client_read = client_read_end;
        // Sequential round-trips (like a real client): the transport
        // dispatches requests concurrently, so the prompt must only
        // be sent after the session/new answer arrived.
        client_write_end
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"session/new\",\"params\":{\"sessionId\":\"s1\",\"cwd\":\"/tmp\"}}\n")
            .await
            .expect("write session/new");
        {
            let mut buf = vec![0u8; 8192];
            let mut got = String::new();
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            while !got.contains("\"id\":9") {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "no session/new answer; got: {got}"
                );
                match tokio::time::timeout(
                    std::time::Duration::from_millis(200),
                    client_read.read(&mut buf),
                )
                .await
                {
                    Ok(Ok(n)) => got.push_str(&String::from_utf8_lossy(&buf[..n])),
                    Ok(Err(e)) => panic!("read: {e}"),
                    Err(_) => {}
                }
            }
        }
        client_write_end
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session/prompt\",\"params\":{\"sessionId\":\"pc-s1\",\"prompt\":\"run it\"}}\n")
            .await
            .expect("write prompt");

        // Read frames until the permission request (or a timeout).
        let mut collected = String::new();
        let mut perm_id: Option<String> = None;
        let mut buf = vec![0u8; 8192];
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while perm_id.is_none() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "no permission request; got: {collected}"
            );
            match tokio::time::timeout(
                std::time::Duration::from_millis(200),
                client_read.read(&mut buf),
            )
            .await
            {
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => {
                    collected.push_str(&String::from_utf8_lossy(&buf[..n]));
                    for line in collected.lines() {
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(line)
                            && v.get("method").and_then(|m| m.as_str())
                                == Some("session/request_permission")
                        {
                            perm_id = v.get("id").and_then(|i| i.as_str()).map(str::to_owned);
                        }
                    }
                }
                Ok(Err(e)) => panic!("read: {e}"),
                Err(_) => {}
            }
        }
        let perm_id = perm_id.expect("permission request id");
        assert!(
            collected.contains("\"session/request_permission\""),
            "permission request on the wire: {collected}"
        );
        // Host answers: allow_once.
        let answer = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":\"{perm_id}\",\"result\":{{\"outcome\":{{\"outcome\":\"selected\",\"optionId\":\"allow_once\"}}}}}}\n"
        );
        client_write_end
            .write_all(answer.as_bytes())
            .await
            .expect("write answer");

        // Prompt result must arrive with end_turn.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut done = false;
        while !done {
            assert!(
                tokio::time::Instant::now() < deadline,
                "no prompt result; got: {collected}"
            );
            match tokio::time::timeout(
                std::time::Duration::from_millis(200),
                client_read.read(&mut buf),
            )
            .await
            {
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => {
                    collected.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if collected.contains("\"stopReason\":\"end_turn\"") {
                        done = true;
                    }
                }
                Ok(Err(e)) => panic!("read: {e}"),
                Err(_) => {}
            }
        }
        assert!(done, "prompt completed after allow: {collected}");
        drop(client_write_end);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), run_server).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn serve_stdio_over_pipes_round_trip() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let server = server();
        let (client_in_read, client_in_write) = tokio::io::duplex(64 * 1024);
        let (server_in_read, mut server_in_write) = tokio::io::duplex(64 * 1024);
        // Cross-wire: client writes go to the server reader; server
        // writes go to the client reader.
        let run_server = {
            let srv = Arc::clone(&server);
            tokio::spawn(
                async move { serve_stdio_over(srv, server_in_read, client_in_write).await },
            )
        };
        let mut client_read = client_in_read;
        server_in_write
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n")
            .await
            .expect("write");
        server_in_write
            .write_all(b"not json\n")
            .await
            .expect("write");
        server_in_write
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/new\",\"params\":{\"cwd\":\"/tmp\"}}\n",
            )
            .await
            .expect("write");

        let mut buffer = vec![0u8; 8192];
        let mut collected = String::new();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while collected.matches('\n').count() < 3 {
            if tokio::time::Instant::now() > deadline {
                panic!("timed out waiting for frames; got: {collected}");
            }
            match tokio::time::timeout(
                std::time::Duration::from_millis(200),
                client_read.read(&mut buffer),
            )
            .await
            {
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => collected.push_str(&String::from_utf8_lossy(&buffer[..n])),
                Ok(Err(e)) => panic!("read: {e}"),
                Err(_) => {}
            }
        }
        assert!(
            collected.contains("\"agentInfo\""),
            "initialize answer: {collected}"
        );
        assert!(
            collected.contains("\"code\":-32700") || collected.contains("\"code\": -32700"),
            "parse error frame: {collected}"
        );
        assert!(
            collected.contains("\"sessionId\""),
            "session/new answer: {collected}"
        );
        drop(server_in_write);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), run_server).await;
    }
}

#[cfg(test)]
mod host_fs_transport_tests {
    use super::*;
    use primecortex_core::AgentConfig;
    use primecortex_tools::ToolRegistry;
    use std::collections::HashMap;
    use std::sync::{Arc as StdArc, Mutex as StdMutex2};

    struct ReadOnce(std::sync::atomic::AtomicBool);
    #[async_trait::async_trait]
    impl primecortex_provider::Provider for ReadOnce {
        fn slug(&self) -> &str {
            "read-once"
        }
        fn default_model(&self) -> &str {
            "read-once-model"
        }
        async fn stream(
            &self,
            _req: primecortex_provider::CompletionRequest,
        ) -> primecortex_types::Result<
            std::pin::Pin<
                Box<
                    dyn futures::Stream<
                            Item = primecortex_types::Result<primecortex_provider::ProviderEvent>,
                        > + Send,
                >,
            >,
        > {
            use primecortex_provider::ProviderEvent;
            use std::sync::atomic::Ordering;
            let mut events = Vec::new();
            if self.0.swap(true, Ordering::SeqCst) {
                events.push(Ok(ProviderEvent::TextDelta("after".to_owned())));
            } else {
                events.push(Ok(ProviderEvent::ToolCall(
                    primecortex_provider::ToolCallRequest {
                        id: "c1".to_owned(),
                        name: "fs.read".to_owned(),
                        arguments: serde_json::json!({ "path": "hosted.txt" }),
                    },
                )));
            }
            events.push(Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
            }));
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn host_fs_callback_round_trips_over_the_wire() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut reg = ToolRegistry::new();
        reg.register(StdArc::new(primecortex_tools::builtins::ReadFileTool));
        let server = StdArc::new(AcpServer::new(
            StdArc::new(ReadOnce(std::sync::atomic::AtomicBool::new(false))),
            StdArc::new(reg),
            AgentConfig::default(),
            "/ws",
        ));
        let (client_read_end, server_write_end) = tokio::io::duplex(64 * 1024);
        let (server_read_end, mut client_write_end) = tokio::io::duplex(64 * 1024);
        let run_server = {
            let srv = StdArc::clone(&server);
            tokio::spawn(
                async move { serve_stdio_over(srv, server_read_end, server_write_end).await },
            )
        };
        let mut client_read = client_read_end;

        // Host advertises fs capabilities at initialize.
        client_write_end
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":0,\"method\":\"initialize\",\"params\":{\"protocolVersion\":1,\"clientCapabilities\":{\"fs\":{\"readTextFile\":true,\"writeTextFile\":true}}}}\n")
            .await
            .expect("write initialize");
        // Sequential round-trips (like a real client): session/new
        // answer first, then the prompt (the transport dispatches
        // requests concurrently, so pipelining would race). The
        // bytes read here (initialize + session/new answers) are
        // kept: the hostFs assertion below inspects them.
        let mut got = String::new();
        client_write_end
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"session/new\",\"params\":{\"sessionId\":\"s1\",\"cwd\":\"/ws\"}}\n")
            .await
            .expect("write session/new");
        {
            let mut buf = vec![0u8; 8192];
            got.clear();
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            while !got.contains("\"id\":9") {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "no session/new answer; got: {got}"
                );
                match tokio::time::timeout(
                    std::time::Duration::from_millis(200),
                    client_read.read(&mut buf),
                )
                .await
                {
                    Ok(Ok(n)) => got.push_str(&String::from_utf8_lossy(&buf[..n])),
                    Ok(Err(e)) => panic!("read: {e}"),
                    Err(_) => {}
                }
            }
        }
        client_write_end
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session/prompt\",\"params\":{\"sessionId\":\"pc-s1\",\"prompt\":\"read it\"}}\n")
            .await
            .expect("write prompt");

        // Fake host: answer fs/read_text_file from a map; the turn
        // completes only if the delegated read returns our content.
        let files: StdMutex2<HashMap<String, String>> = StdMutex2::new(
            [("/ws/hosted.txt".to_owned(), "hosted via wire".to_owned())]
                .into_iter()
                .collect(),
        );
        let mut collected = got.clone();
        let mut answered = false;
        let mut done = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(8);
        let mut buf = vec![0u8; 8192];
        let mut pending_request: Option<(String, String)> = None;
        while !done {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out; got: {collected} answered={answered}"
            );
            match tokio::time::timeout(
                std::time::Duration::from_millis(200),
                client_read.read(&mut buf),
            )
            .await
            {
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => {
                    collected.push_str(&String::from_utf8_lossy(&buf[..n]));
                    for line in collected.clone().lines() {
                        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
                            continue;
                        };
                        if v.get("method").and_then(|m| m.as_str()) == Some("fs/read_text_file")
                            && let Some(id) = v.get("id").and_then(|i| i.as_str())
                        {
                            pending_request = Some((
                                id.to_owned(),
                                v.pointer("/params/path")
                                    .and_then(|p| p.as_str())
                                    .unwrap_or("")
                                    .to_owned(),
                            ));
                        }
                        // Deterministic: only consider the turn done
                        // AFTER our fs answer was sent (the previous
                        // version raced: end_turn could be observed
                        // before the pending request was parsed).
                        if answered && collected.contains("\"stopReason\":\"end_turn\"") {
                            done = true;
                        }
                    }
                }
                Ok(Err(e)) => panic!("read: {e}"),
                Err(_) => {}
            }
            if let Some((id, path)) = pending_request.take()
                && !answered
            {
                answered = true;
                let content = files
                    .lock()
                    .ok()
                    .and_then(|g| g.get(&path).cloned())
                    .unwrap_or_default();
                let answer = format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":\"{id}\",\"result\":{{\"content\":{}}}}}\n",
                    serde_json::to_string(&content).expect("content json")
                );
                client_write_end
                    .write_all(answer.as_bytes())
                    .await
                    .expect("write fs answer");
            }
        }
        assert!(
            answered,
            "host fs callback must have been asked: {collected}"
        );
        assert!(done, "prompt must complete after host read: {collected}");
        // Wire shape (ACP v1): {path, sessionId}, never absolutePath.
        assert!(
            !collected.contains("absolutePath"),
            "host-fs must not send absolutePath: {collected}"
        );
        assert!(
            collected.contains("\"path\":\"/ws/hosted.txt\""),
            "host-fs path field: {collected}"
        );
        assert!(
            collected.contains("\"sessionId\":\"pc-s1\""),
            "host-fs sessionId field: {collected}"
        );
        assert!(
            collected.contains("hostFs") || collected.contains("\"readTextFile\":true"),
            "initialize _meta must report hostFs: {collected}"
        );
        drop(client_write_end);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), run_server).await;
    }
}
