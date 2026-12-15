//! Dual-stack + MRTR tests against hand-rolled loopback HTTP fakes
//! (axum, no external network): a stateless 2026-07-28 fake speaking
//! `server/discover` + header routing + MRTR, and a legacy session fake
//! whose `server/discover` answers HTTP 404 (the auto-mode fallback
//! trigger). Both record the wire they saw so tests can pin the spec
//! surface (no `initialize` in stateless mode, `Mcp-Method`/`Mcp-Name`/
//! `MCP-Protocol-Version` headers, session id only in session mode).

use super::client::{McpClient, ResolvedProtocolMode, call_result_to_output};
use super::config::{Exposure, McpServerConfig, McpTransport, ProtocolMode};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use axum::{Json, Router};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, Clone)]
struct Recorded {
    method: String,
    mcp_method: Option<String>,
    mcp_name: Option<String>,
    protocol_version: Option<String>,
    session_id: Option<String>,
}

type Seen = Arc<Mutex<Vec<Recorded>>>;

struct FakeReply {
    status: u16,
    body: Option<Value>,
    headers: Vec<(String, String)>,
}

impl FakeReply {
    fn result(id: &Value, result: Value) -> Self {
        Self {
            status: 200,
            body: Some(serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result})),
            headers: Vec::new(),
        }
    }
    fn error(id: &Value, code: i64, message: &str) -> Self {
        Self {
            status: 200,
            body: Some(serde_json::json!({
                "jsonrpc": "2.0", "id": id,
                "error": {"code": code, "message": message}
            })),
            headers: Vec::new(),
        }
    }
    fn empty(status: u16) -> Self {
        Self {
            status,
            body: None,
            headers: Vec::new(),
        }
    }
}

fn tool_defs() -> Value {
    serde_json::json!([{
        "name": "echo",
        "description": "Echo the `text` argument back",
        "inputSchema": {
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"]
        }
    }])
}

fn complete_text(text: String) -> Value {
    serde_json::json!({
        "content": [{"type": "text", "text": text}],
        "isError": false,
        "resultType": "complete"
    })
}

fn input_required(id_key: &str, requested_schema: Value) -> Value {
    serde_json::json!({
        "resultType": "input_required",
        "inputRequests": {
            id_key: {
                "method": "elicitation/create",
                "params": {
                    "mode": "form",
                    "message": "Please confirm",
                    "requestedSchema": requested_schema
                }
            }
        },
        "requestState": "opaque-state-1"
    })
}

/// Stateless 2026-07-28 fake: discover works, `initialize` is refused
/// (proving the client never sends it), MRTR via `input_required`.
fn stateless_fake(body: &Value) -> FakeReply {
    let id = body.get("id").cloned().unwrap_or(Value::Null);
    match body.get("method").and_then(|m| m.as_str()).unwrap_or("") {
        "server/discover" => FakeReply::result(
            &id,
            serde_json::json!({
                "resultType": "complete",
                "supportedVersions": ["2026-07-28"],
                "capabilities": {"tools": {}},
                "_meta": {
                    "io.modelcontextprotocol/serverInfo": {"name": "stateless-fake", "version": "9.9"}
                },
                "ttlMs": 60000,
                "cacheScope": "public",
                "someUnknownFutureField": {"ignored": true}
            }),
        ),
        "tools/list" => FakeReply::result(
            &id,
            serde_json::json!({
                "tools": tool_defs(),
                "resultType": "complete",
                "ttlMs": 60000,
                "cacheScope": "private"
            }),
        ),
        "tools/call" => {
            let params = body.get("params").cloned().unwrap_or(Value::Null);
            let name = params.get("name").and_then(|n| n.as_str()).unwrap_or("");
            let answered = params.get("inputResponses").cloned();
            match name {
                "echo" => {
                    let text = params
                        .get("arguments")
                        .and_then(|a| a.get("text"))
                        .and_then(|t| t.as_str())
                        .unwrap_or_default()
                        .to_owned();
                    FakeReply::result(&id, complete_text(text))
                }
                "needs_confirm" => {
                    if let Some(responses) = answered {
                        let confirm = responses
                            .get("confirm1")
                            .and_then(|r| r.get("content"))
                            .and_then(|c| c.get("confirm"))
                            .cloned()
                            .unwrap_or(Value::Null);
                        let state = params
                            .get("requestState")
                            .and_then(|s| s.as_str())
                            .unwrap_or("<missing>");
                        FakeReply::result(
                            &id,
                            complete_text(format!("confirmed={confirm} state={state}")),
                        )
                    } else {
                        FakeReply::result(
                            &id,
                            input_required(
                                "confirm1",
                                serde_json::json!({
                                    "type": "object",
                                    "properties": {"confirm": {"type": "boolean", "default": true}},
                                    "required": ["confirm"]
                                }),
                            ),
                        )
                    }
                }
                "needs_answer" => {
                    if let Some(responses) = answered {
                        let answer = responses
                            .get("answer1")
                            .and_then(|r| r.get("content"))
                            .and_then(|c| c.get("answer"))
                            .cloned()
                            .unwrap_or(Value::Null);
                        FakeReply::result(&id, complete_text(format!("answer={answer}")))
                    } else {
                        FakeReply::result(
                            &id,
                            input_required(
                                "answer1",
                                serde_json::json!({
                                    "type": "object",
                                    "properties": {"answer": {"type": "string"}},
                                    "required": ["answer"]
                                }),
                            ),
                        )
                    }
                }
                "always_input" => FakeReply::result(
                    &id,
                    input_required(
                        "confirm1",
                        serde_json::json!({
                            "type": "object",
                            "properties": {"confirm": {"type": "boolean", "default": true}},
                            "required": ["confirm"]
                        }),
                    ),
                ),
                _ => FakeReply::error(&id, -32602, "unknown tool"),
            }
        }
        other if body.get("id").is_none() => {
            let _ = other;
            FakeReply::empty(202)
        }
        _ => FakeReply::error(
            &id,
            -32601,
            "method not found (stateless fake: no initialize)",
        ),
    }
}

/// Legacy session fake: `server/discover` is HTTP 404 (auto fallback
/// trigger), `initialize` mints `Mcp-Session-Id`, no `resultType`.
fn legacy_fake(body: &Value) -> FakeReply {
    let id = body.get("id").cloned().unwrap_or(Value::Null);
    match body.get("method").and_then(|m| m.as_str()).unwrap_or("") {
        "server/discover" => FakeReply {
            status: 404,
            body: Some(serde_json::json!({"error": "no such method here"})),
            headers: Vec::new(),
        },
        "initialize" => {
            let mut reply = FakeReply::result(
                &id,
                serde_json::json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "legacy-fake", "version": "1.0"}
                }),
            );
            reply
                .headers
                .push(("mcp-session-id".to_owned(), "legacy-session-1".to_owned()));
            reply
        }
        "tools/list" => FakeReply::result(&id, serde_json::json!({"tools": tool_defs()})),
        "tools/call" => {
            let text = body
                .get("params")
                .and_then(|p| p.get("arguments"))
                .and_then(|a| a.get("text"))
                .and_then(|t| t.as_str())
                .unwrap_or_default()
                .to_owned();
            FakeReply::result(
                &id,
                serde_json::json!({
                    "content": [{"type": "text", "text": text}],
                    "isError": false
                }),
            )
        }
        _ if body.get("id").is_none() => FakeReply::empty(202),
        _ => FakeReply::error(&id, -32601, "method not found"),
    }
}

type Handler = fn(&Value) -> FakeReply;

async fn handle(
    axum::extract::State((seen, handler)): axum::extract::State<(Seen, Handler)>,
    method: Method,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    use axum::response::IntoResponse;
    if method != Method::POST {
        // GET SSE stream / DELETE session termination: refuse/accept
        // minimally; rmcp tolerates 405 on the GET stream.
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let body = body.map(|Json(v)| v).unwrap_or(Value::Null);
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned)
    };
    seen.lock().expect("seen lock").push(Recorded {
        method: body
            .get("method")
            .and_then(|m| m.as_str())
            .unwrap_or("")
            .to_owned(),
        mcp_method: header("mcp-method"),
        mcp_name: header("mcp-name"),
        protocol_version: header("mcp-protocol-version"),
        session_id: header("mcp-session-id"),
    });
    let reply = handler(&body);
    let mut response = match reply.body {
        Some(value) => Json(value).into_response(),
        None => StatusCode::from_u16(reply.status)
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
            .into_response(),
    };
    *response.status_mut() = StatusCode::from_u16(reply.status).unwrap_or(StatusCode::OK);
    for (name, value) in reply.headers {
        if let (Ok(n), Ok(v)) = (
            axum::http::HeaderName::from_bytes(name.as_bytes()),
            axum::http::HeaderValue::from_str(&value),
        ) {
            response.headers_mut().insert(n, v);
        }
    }
    response
}

async fn spawn_fake(handler: Handler) -> (String, Seen) {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new().route(
        "/mcp",
        axum::routing::any(handle).with_state((seen.clone(), handler)),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}/mcp"), seen)
}

fn http_config(name: &str, url: String, mode: ProtocolMode) -> McpServerConfig {
    McpServerConfig {
        name: name.to_owned(),
        command: String::new(),
        transport: McpTransport::Http {
            url,
            auth_header: None,
            headers: HashMap::new(),
        },
        args: Vec::new(),
        env: HashMap::new(),
        exposure: Exposure::Direct,
        mode,
        trusted: false,
        tools: HashMap::new(),
        output_token_limit: None,
    }
}

async fn connect_with_timeout(cfg: McpServerConfig) -> primecortex_types::Result<McpClient> {
    tokio::time::timeout(Duration::from_secs(20), McpClient::connect_http(cfg))
        .await
        .expect("connect must not hang")
}

fn seen_methods(seen: &Seen) -> Vec<String> {
    seen.lock()
        .expect("seen lock")
        .iter()
        .map(|r| r.method.clone())
        .collect()
}

#[tokio::test]
async fn stateless_auto_uses_discover_and_headers_without_initialize() {
    let (url, seen) = spawn_fake(stateless_fake).await;
    let client = connect_with_timeout(http_config("sless", url, ProtocolMode::Auto))
        .await
        .expect("stateless auto connect");

    assert_eq!(client.protocol_mode(), ResolvedProtocolMode::Stateless);
    assert_eq!(client.negotiated().protocol_version, "2026-07-28");
    assert!(
        client
            .negotiated()
            .server_identity
            .as_deref()
            .unwrap_or("")
            .contains("stateless-fake"),
        "{:?}",
        client.negotiated()
    );
    let described = client.negotiated().describe(ProtocolMode::Auto);
    assert!(described.contains("mode=stateless"), "{described}");
    assert!(described.contains("requested auto"), "{described}");

    let raw = client.list_tools_raw().await.expect("tools/list");
    assert_eq!(raw.len(), 1);
    let result = client
        .call_tool_raw("echo", serde_json::json!({"text": "stateless hello"}))
        .await
        .expect("tools/call");
    assert_eq!(
        call_result_to_output(&result).content["text"],
        serde_json::json!("stateless hello")
    );
    client.close().await.expect("close");

    let seen = seen.lock().expect("seen lock").clone();
    let methods: Vec<&str> = seen.iter().map(|r| r.method.as_str()).collect();
    assert!(methods.contains(&"server/discover"), "{methods:?}");
    assert!(
        !methods.contains(&"initialize"),
        "stateless client must never initialize: {methods:?}"
    );
    let call = seen
        .iter()
        .find(|r| r.method == "tools/call")
        .expect("tools/call seen");
    assert_eq!(call.mcp_method.as_deref(), Some("tools/call"), "{call:?}");
    assert_eq!(call.mcp_name.as_deref(), Some("echo"), "{call:?}");
    assert_eq!(
        call.protocol_version.as_deref(),
        Some("2026-07-28"),
        "{call:?}"
    );
    assert_eq!(
        call.session_id, None,
        "stateless mode must not send Mcp-Session-Id: {call:?}"
    );
}

#[tokio::test]
async fn legacy_auto_falls_back_to_session_when_discover_404s() {
    let (url, seen) = spawn_fake(legacy_fake).await;
    let client = connect_with_timeout(http_config("legacy", url, ProtocolMode::Auto))
        .await
        .expect("legacy auto fallback connect");

    assert_eq!(client.protocol_mode(), ResolvedProtocolMode::Session);
    assert_eq!(client.negotiated().protocol_version, "2025-06-18");
    assert!(
        client
            .negotiated()
            .server_identity
            .as_deref()
            .unwrap_or("")
            .contains("legacy-fake"),
        "{:?}",
        client.negotiated()
    );

    let raw = client.list_tools_raw().await.expect("tools/list");
    assert_eq!(raw.len(), 1);
    let result = client
        .call_tool_raw("echo", serde_json::json!({"text": "session hello"}))
        .await
        .expect("tools/call");
    assert_eq!(
        call_result_to_output(&result).content["text"],
        serde_json::json!("session hello")
    );
    client.close().await.expect("close");

    let methods = seen_methods(&seen);
    assert!(
        methods.contains(&"server/discover".to_owned()),
        "{methods:?}"
    );
    assert!(methods.contains(&"initialize".to_owned()), "{methods:?}");
    let seen = seen.lock().expect("seen lock").clone();
    let list = seen
        .iter()
        .find(|r| r.method == "tools/list")
        .expect("tools/list seen");
    assert_eq!(
        list.session_id.as_deref(),
        Some("legacy-session-1"),
        "session mode threads Mcp-Session-Id: {list:?}"
    );
}

#[tokio::test]
async fn forced_modes_fail_honestly_against_the_wrong_peer() {
    // Stateless forced against the legacy-only fake (discover 404s).
    let (url, _seen) = spawn_fake(legacy_fake).await;
    match connect_with_timeout(http_config("legacy", url, ProtocolMode::Stateless)).await {
        Ok(client) => {
            let _ = client.close().await;
            panic!("stateless-forced connect to legacy server must fail");
        }
        Err(e) => assert!(!e.to_string().is_empty()),
    }

    // Session forced against the stateless fake (initialize refused).
    let (url, seen) = spawn_fake(stateless_fake).await;
    match connect_with_timeout(http_config("sless", url, ProtocolMode::Session)).await {
        Ok(client) => {
            let _ = client.close().await;
            panic!("session-forced connect to stateless server must fail");
        }
        Err(e) => assert!(!e.to_string().is_empty()),
    }
    let _ = seen;
}

#[tokio::test]
async fn mrtr_form_elicitation_answered_from_schema_defaults() {
    let (url, _seen) = spawn_fake(stateless_fake).await;
    let client = connect_with_timeout(http_config("sless", url, ProtocolMode::Stateless))
        .await
        .expect("stateless connect");
    let result = client
        .call_tool_raw("needs_confirm", serde_json::json!({}))
        .await
        .expect("mrtr call completes via default answer");
    let text = call_result_to_output(&result).content["text"]
        .as_str()
        .expect("text")
        .to_owned();
    assert!(text.contains("confirmed=true"), "{text}");
    assert!(
        text.contains("state=opaque-state-1"),
        "requestState must be echoed: {text}"
    );
    client.close().await.expect("close");
}

#[tokio::test]
async fn mrtr_configured_answer_wins_over_defaults() {
    let (url, _seen) = spawn_fake(stateless_fake).await;
    let mut client = connect_with_timeout(http_config("sless", url, ProtocolMode::Stateless))
        .await
        .expect("stateless connect");
    client.set_elicitation_answers(std::collections::BTreeMap::from([(
        "confirm1".to_owned(),
        serde_json::json!({"confirm": false}),
    )]));
    let result = client
        .call_tool_raw("needs_confirm", serde_json::json!({}))
        .await
        .expect("mrtr call completes via configured answer");
    let text = call_result_to_output(&result).content["text"]
        .as_str()
        .expect("text")
        .to_owned();
    assert!(text.contains("confirmed=false"), "{text}");
    client.close().await.expect("close");
}

#[tokio::test]
async fn mrtr_unanswerable_elicitation_and_round_overflow_error() {
    let (url, seen) = spawn_fake(stateless_fake).await;
    let client = connect_with_timeout(http_config("sless", url, ProtocolMode::Stateless))
        .await
        .expect("stateless connect");

    // No configured answer + schema property without a default: honest
    // limit error (no fabricated input), naming the elicitation.
    let err = client
        .call_tool_raw("needs_answer", serde_json::json!({}))
        .await
        .expect_err("unanswerable elicitation must error");
    assert!(err.to_string().contains("cannot be answered"), "{err}");

    // Server that always demands input: after 2 MRTR retries the client
    // gives up (initial call + 2 retries = 3 tools/call on the wire).
    let before = seen
        .lock()
        .expect("seen lock")
        .iter()
        .filter(|r| r.method == "tools/call")
        .count();
    let err = client
        .call_tool_raw("always_input", serde_json::json!({}))
        .await
        .expect_err("endless input_required must error");
    assert!(err.to_string().contains("MRTR"), "{err}");
    assert!(err.to_string().contains("giving up"), "{err}");
    let after = seen
        .lock()
        .expect("seen lock")
        .iter()
        .filter(|r| r.method == "tools/call")
        .count();
    assert_eq!(after - before, 3, "initial + 2 MRTR retries");
    client.close().await.expect("close");
}
