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
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Semaphore, mpsc};

/// JSON-RPC error code for a line exceeding the size limit.
const LINE_TOO_LONG: i32 = -32600;
/// JSON-RPC error code when too many requests are already in flight.
const TOO_MANY_REQUESTS: i32 = -32000;

/// Default maximum inbound line length (16 MiB).
pub const DEFAULT_MAX_LINE_BYTES: usize = 16 * 1024 * 1024;
/// Default maximum concurrently dispatched request tasks.
pub const DEFAULT_MAX_CONCURRENT_REQUESTS: usize = 8;
/// Default outbound frame queue capacity.
pub const DEFAULT_OUTBOUND_CAPACITY: usize = 256;

/// Resource limits for the stdio transport.
#[derive(Debug, Clone)]
pub struct TransportLimits {
    /// Maximum bytes per inbound line (excluding the newline).
    pub max_line_bytes: usize,
    /// Maximum request tasks running at once; excess requests get an
    /// immediate JSON-RPC error instead of spawning unbounded work.
    pub max_concurrent_requests: usize,
    /// Outbound queue capacity per class (CLI-15): `session/update`
    /// notifications drop when their queue is full (slow reader);
    /// response/request frames travel on a separate priority queue
    /// of the same capacity and are only ever dropped if *that*
    /// queue also fills — responses are bounded by the concurrent
    /// request cap, notifications are not.
    pub outbound_capacity: usize,
}

impl Default for TransportLimits {
    fn default() -> Self {
        Self {
            max_line_bytes: DEFAULT_MAX_LINE_BYTES,
            max_concurrent_requests: DEFAULT_MAX_CONCURRENT_REQUESTS,
            outbound_capacity: DEFAULT_OUTBOUND_CAPACITY,
        }
    }
}

enum LineRead {
    Line(String),
    TooLong,
    Eof,
}

/// Read one newline-terminated line, bounded at `limit` bytes.
/// An over-limit line is consumed up to its newline (so the next
/// line parses cleanly) and reported as [`LineRead::TooLong`].
async fn next_line_bounded<R>(reader: &mut R, limit: usize) -> std::io::Result<LineRead>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    let mut out: Vec<u8> = Vec::new();
    loop {
        // Copy the available chunk out, then consume it (fill_buf
        // borrows the reader, so consume must happen after the copy).
        let (chunk_len, newline_at) = {
            let buf = reader.fill_buf().await?;
            if buf.is_empty() {
                let line = String::from_utf8_lossy(&out).into_owned();
                return Ok(if out.is_empty() {
                    LineRead::Eof
                } else {
                    LineRead::Line(line)
                });
            }
            let newline_at = buf.iter().position(|b| *b == b'\n');
            let take = newline_at.map_or(buf.len(), |p| p + 1);
            out.extend_from_slice(&buf[..take]);
            (take, newline_at)
        };
        reader.consume(chunk_len);
        if out.len() > limit {
            if newline_at.is_some() {
                return Ok(LineRead::TooLong);
            }
            // Drain the remainder of the over-long line.
            loop {
                let (drained, hit_newline) = {
                    let buf = reader.fill_buf().await?;
                    if buf.is_empty() {
                        (0, true)
                    } else {
                        let pos = buf.iter().position(|b| *b == b'\n');
                        let n = pos.map_or(buf.len(), |p| p + 1);
                        (n, pos.is_some())
                    }
                };
                if drained == 0 {
                    return Ok(LineRead::TooLong);
                }
                reader.consume(drained);
                if hit_newline {
                    return Ok(LineRead::TooLong);
                }
            }
        }
        if newline_at.is_some() {
            let text = String::from_utf8_lossy(&out).into_owned();
            return Ok(LineRead::Line(
                text.trim_end_matches('\n')
                    .trim_end_matches('\r')
                    .to_owned(),
            ));
        }
    }
}

/// CLI-15 frame classes: responses (`id`, no `method`) and
/// agent→client requests (`id` + `method`, e.g. permission asks)
/// are priority — a client is actively waiting on them. Plain
/// notifications (`method`, no `id`: `session/update`) are the
/// droppable class when the reader stalls.
fn frame_is_priority(frame: &serde_json::Value) -> bool {
    frame.get("id").is_some() || frame.get("method").is_none()
}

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
    serve_stdio_with_limits(server, reader, writer, TransportLimits::default()).await
}

/// Serve `server` over arbitrary byte streams with explicit
/// [`TransportLimits`]: bounded outbound queue, bounded concurrent
/// request tasks, and a maximum inbound line length (over-long
/// lines get a JSON-RPC error and are drained up to their newline).
///
/// # Errors
/// Same contract as [`serve_stdio`]; per-line limit/parse errors are
/// answered in-band and do not end the loop.
pub async fn serve_stdio_with_limits<R, W>(
    server: Arc<AcpServer>,
    reader: R,
    writer: W,
    limits: TransportLimits,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let capacity = limits.outbound_capacity.max(1);
    let (priority_tx, mut priority_rx) = mpsc::channel::<String>(capacity);
    let (tx, mut rx) = mpsc::channel::<String>(capacity);
    let frame_writer: WireWriter = Arc::new(move |frame| {
        if let Ok(line) = serde_json::to_string(&frame) {
            // Bounded queues: never block the synchronous wire
            // callback. Notifications drop first (their queue is
            // separate); priority frames (responses, agent→client
            // requests) drop only if their own queue fills, which
            // the concurrent-request cap keeps unreachable in
            // practice (CLI-15).
            if frame_is_priority(&frame) {
                let _ = priority_tx.try_send(line);
            } else {
                let _ = tx.try_send(line);
            }
        }
    });
    server.set_wire_writer(Arc::clone(&frame_writer));

    let mut writer = writer;
    let writer_task = tokio::spawn(async move {
        let mut priority_open = true;
        let mut normal_open = true;
        while priority_open || normal_open {
            // Biased: a queued priority frame always overtakes
            // queued notifications; order within each class is FIFO.
            let next = tokio::select! {
                biased;
                line = priority_rx.recv(), if priority_open => ('p', line),
                line = rx.recv(), if normal_open => ('n', line),
            };
            let mut line = match next {
                ('p', Some(line)) => line,
                ('p', None) => {
                    priority_open = false;
                    continue;
                }
                ('n', Some(line)) => line,
                ('n', None) => {
                    normal_open = false;
                    continue;
                }
                _ => continue,
            };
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

    let request_permits = Arc::new(Semaphore::new(limits.max_concurrent_requests.max(1)));
    let mut reader = BufReader::new(reader);
    let mut read_error: Option<std::io::Error> = None;
    loop {
        match next_line_bounded(&mut reader, limits.max_line_bytes).await {
            Ok(LineRead::Line(line)) => {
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
                    match Arc::clone(&request_permits).try_acquire_owned() {
                        Ok(permit) => {
                            let srv = Arc::clone(&server);
                            let respond: WireWriter = frame_writer.clone();
                            tokio::spawn(async move {
                                let _permit = permit;
                                let response = srv.handle(&value).await;
                                respond(response);
                            });
                        }
                        Err(_) => {
                            frame_writer(serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": value.get("id").cloned().unwrap_or(serde_json::Value::Null),
                                "error": {"code": TOO_MANY_REQUESTS, "message": "too many concurrent requests"},
                            }));
                        }
                    }
                } else if has_method {
                    server.handle_notification(&value).await;
                } else if has_id {
                    // Response to an agent→client request (permission answer).
                    server.resolve_wire_response(&value);
                }
                // Frames with neither id nor method are ignored.
            }
            Ok(LineRead::TooLong) => {
                frame_writer(serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": {"code": LINE_TOO_LONG, "message": format!("line too long (max {} bytes)", limits.max_line_bytes)},
                }));
            }
            Ok(LineRead::Eof) => break,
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn over_long_line_gets_error_and_next_line_still_parses() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let server = server();
        let (client_read_end, server_write_end) = tokio::io::duplex(64 * 1024);
        let (server_read_end, mut client_write_end) = tokio::io::duplex(64 * 1024);
        let limits = TransportLimits {
            max_line_bytes: 64,
            ..TransportLimits::default()
        };
        let run_server = {
            let srv = Arc::clone(&server);
            tokio::spawn(async move {
                serve_stdio_with_limits(srv, server_read_end, server_write_end, limits).await
            })
        };
        let mut client_read = client_read_end;
        // One oversized (but otherwise valid JSON-RPC) line, then a
        // normal request on the very next line.
        let oversized = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":77,\"method\":\"initialize\",\"params\":{{\"pad\":\"{}\"}}}}\n",
            "x".repeat(200)
        );
        client_write_end
            .write_all(oversized.as_bytes())
            .await
            .expect("write oversized");
        client_write_end
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n")
            .await
            .expect("write valid");

        let mut buffer = vec![0u8; 8192];
        let mut collected = String::new();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while !(collected.contains("\"code\":-32600") && collected.contains("\"agentInfo\"")) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out; got: {collected}"
            );
            match tokio::time::timeout(
                std::time::Duration::from_millis(200),
                client_read.read(&mut buffer),
            )
            .await
            {
                Ok(Ok(n)) => collected.push_str(&String::from_utf8_lossy(&buffer[..n])),
                Ok(Err(e)) => panic!("read: {e}"),
                Err(_) => {}
            }
        }
        assert!(
            collected.contains("line too long"),
            "limit frame: {collected}"
        );
        drop(client_write_end);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), run_server).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn excess_concurrent_requests_get_error_not_unbounded_spawns() {
        use primecortex_provider::ProviderEvent;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        /// Provider whose stream never completes: a prompt turn
        /// holds its request permit indefinitely.
        struct Hanging;
        #[async_trait::async_trait]
        impl primecortex_provider::Provider for Hanging {
            fn slug(&self) -> &str {
                "hanging"
            }
            fn default_model(&self) -> &str {
                "hanging-model"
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
                Ok(Box::pin(futures::stream::pending()))
            }
        }

        let server = Arc::new(AcpServer::new(
            Arc::new(Hanging),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            "/tmp",
        ));
        let (client_read_end, server_write_end) = tokio::io::duplex(64 * 1024);
        let (server_read_end, mut client_write_end) = tokio::io::duplex(64 * 1024);
        let limits = TransportLimits {
            max_concurrent_requests: 1,
            ..TransportLimits::default()
        };
        let run_server = {
            let srv = Arc::clone(&server);
            tokio::spawn(async move {
                serve_stdio_with_limits(srv, server_read_end, server_write_end, limits).await
            })
        };
        let mut client_read = client_read_end;
        // Deterministic approach: session/new (fast) releases its
        // permit; then session/prompt with the hanging provider
        // holds it. The next initialize must get the limit error.
        client_write_end
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"session/new\",\"params\":{\"cwd\":\"/tmp\"}}\n")
            .await
            .expect("write session/new");
        let mut buffer = vec![0u8; 8192];
        let mut collected = String::new();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while !collected.contains("\"id\":9") {
            assert!(
                tokio::time::Instant::now() < deadline,
                "no session/new: {collected}"
            );
            match tokio::time::timeout(
                std::time::Duration::from_millis(200),
                client_read.read(&mut buffer),
            )
            .await
            {
                Ok(Ok(n)) => collected.push_str(&String::from_utf8_lossy(&buffer[..n])),
                Ok(Err(e)) => panic!("read: {e}"),
                Err(_) => {}
            }
        }
        let sid = {
            let line = collected
                .lines()
                .find(|l| l.contains("\"id\":9"))
                .expect("frame");
            let v: serde_json::Value = serde_json::from_str(line).expect("parse frame");
            v.pointer("/result/sessionId")
                .and_then(|s| s.as_str())
                .expect("sessionId")
                .to_owned()
        };
        let prompt = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session/prompt\",\"params\":{{\"sessionId\":\"{sid}\",\"prompt\":\"hang\"}}}}\n"
        );
        client_write_end
            .write_all(prompt.as_bytes())
            .await
            .expect("write prompt");
        // Give the prompt task a moment to take the permit.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        client_write_end
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"initialize\",\"params\":{}}\n")
            .await
            .expect("write initialize");
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut refused = false;
        while !refused {
            assert!(
                tokio::time::Instant::now() < deadline,
                "no refusal frame; got: {collected}"
            );
            match tokio::time::timeout(
                std::time::Duration::from_millis(200),
                client_read.read(&mut buffer),
            )
            .await
            {
                Ok(Ok(n)) => {
                    collected.push_str(&String::from_utf8_lossy(&buffer[..n]));
                    refused = collected.contains("\"code\":-32000");
                }
                Ok(Err(e)) => panic!("read: {e}"),
                Err(_) => {}
            }
        }
        assert!(
            collected.contains("too many concurrent requests"),
            "{collected}"
        );
        drop(client_write_end);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), run_server).await;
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

    /// Writer that pends every write until the test opens the gate,
    /// then captures all bytes (CLI-15: a stalled reader).
    #[derive(Clone)]
    struct GateWriter {
        open: Arc<std::sync::atomic::AtomicBool>,
        waker: Arc<std::sync::Mutex<Option<std::task::Waker>>>,
        captured: Arc<std::sync::Mutex<Vec<u8>>>,
    }

    impl GateWriter {
        fn open_gate(&self) {
            self.open.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Ok(mut guard) = self.waker.lock()
                && let Some(waker) = guard.take()
            {
                waker.wake();
            }
        }
    }

    impl tokio::io::AsyncWrite for GateWriter {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            if self.open.load(std::sync::atomic::Ordering::SeqCst) {
                if let Ok(mut guard) = self.captured.lock() {
                    guard.extend_from_slice(buf);
                }
                std::task::Poll::Ready(Ok(buf.len()))
            } else {
                if let Ok(mut guard) = self.waker.lock() {
                    *guard = Some(cx.waker().clone());
                }
                std::task::Poll::Pending
            }
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// Provider streaming many text deltas (fills the outbound queue
    /// with `session/update` notifications) then a clean stop.
    struct ChattyProvider;

    #[async_trait::async_trait]
    impl primecortex_provider::Provider for ChattyProvider {
        fn slug(&self) -> &str {
            "chatty"
        }

        fn default_model(&self) -> &str {
            "chatty-model"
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
            let mut events: Vec<_> = (0..12)
                .map(|i| Ok(ProviderEvent::TextDelta(format!("chunk{i} "))))
                .collect();
            events.push(Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
            }));
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }

    /// CLI-15: with a stalled reader filling the outbound queue with
    /// `session/update` notifications, the final `session/prompt`
    /// *response* must still be delivered once the reader resumes —
    /// notifications are the droppable class, responses are not.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn prompt_response_survives_full_notification_queue() {
        use tokio::io::AsyncWriteExt as _;
        let server = Arc::new(AcpServer::new(
            Arc::new(ChattyProvider),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            "/tmp",
        ));
        let gate = GateWriter {
            open: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            waker: Arc::new(std::sync::Mutex::new(None)),
            captured: Arc::new(std::sync::Mutex::new(Vec::new())),
        };
        let captured = Arc::clone(&gate.captured);
        let gate_handle = gate.clone();
        let (_client_read_end, _server_write_end) = tokio::io::duplex(64 * 1024);
        let (server_read_end, mut client_write_end) = tokio::io::duplex(64 * 1024);
        let limits = TransportLimits {
            max_line_bytes: DEFAULT_MAX_LINE_BYTES,
            max_concurrent_requests: DEFAULT_MAX_CONCURRENT_REQUESTS,
            outbound_capacity: 4,
        };
        let run_server = {
            let srv = Arc::clone(&server);
            tokio::spawn(async move {
                serve_stdio_with_limits(srv, server_read_end, gate, limits).await
            })
        };
        for line in [
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/new\",\"params\":{\"sessionId\":\"s1\",\"cwd\":\"/tmp\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"session/prompt\",\"params\":{\"sessionId\":\"pc-s1\",\"prompt\":[{\"type\":\"text\",\"text\":\"hi\"}]}}\n",
        ] {
            client_write_end
                .write_all(line.as_bytes())
                .await
                .expect("write");
            client_write_end.flush().await.expect("flush");
            // Let each request task finish and queue its frame while
            // the writer is still gated (sequential like a real client).
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        // Reader resumes: queued frames drain. The prompt response
        // (id 3) must be among them even though the notification
        // queue overflowed and dropped updates.
        gate_handle.open_gate();
        let mut delivered = String::new();
        for _ in 0..100 {
            if let Ok(guard) = captured.lock() {
                delivered = String::from_utf8_lossy(&guard).into_owned();
            }
            if delivered.contains("\"id\":3") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(
            delivered.contains("\"id\":3") && delivered.contains("end_turn"),
            "prompt response must survive a full notification queue: {delivered}"
        );
        drop(client_write_end);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), run_server).await;
    }
}
