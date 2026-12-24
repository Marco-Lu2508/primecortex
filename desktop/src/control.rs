//! Loopback control listener: the backend process asks the shell to
//! open, list, activate or close browser tabs, to draw on the screen and to
//! ask the user before a step of desktop control.
//!
//! One JSON line per connection, authenticated with a random token
//! that only the backend child receives.

use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::time::Duration;

/// Longest accepted request line.
const MAX_LINE: u64 = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ControlOp {
    Open {
        profile: String,
        #[serde(default)]
        private: bool,
        /// Chat whose agent works in the tab.
        #[serde(default)]
        chat: String,
    },
    /// The agent of a chat begins or ends a turn.
    ChatWorks {
        chat: String,
        working: bool,
    },
    List,
    Activate {
        target_id: String,
    },
    Close {
        target_id: String,
    },
    CloseProfile {
        profile: String,
    },
    /// Drawings on top of the screen (`overlay.rs`).
    Overlay {
        #[serde(default)]
        screen: Option<(i32, i32, i32, i32)>,
        #[serde(default)]
        items: Vec<serde_json::Value>,
        #[serde(default)]
        seconds: u64,
    },
    /// The agent switches live desktop control on, or hands it a task.
    Skydive {
        #[serde(default)]
        task: String,
    },
    /// A second app launch brings the running window to the front.
    Focus,
    /// A step of desktop control waits for the user. The reply follows
    /// with the answer.
    Ask {
        kind: String,
        #[serde(default)]
        app: String,
        #[serde(default)]
        sensitive: String,
        #[serde(default)]
        seconds: u64,
    },
    /// `computer.use` begins or ends controlling the desktop in a chat.
    Control {
        active: bool,
        #[serde(default)]
        session_id: String,
    },
}

impl ControlOp {
    /// How long the UI thread may take to answer.
    pub fn time_limit(&self) -> Duration {
        match self {
            Self::Ask { seconds, .. } if *seconds > 0 => Duration::from_secs(seconds + 10),
            Self::Ask { .. } => Duration::from_secs(120),
            _ => Duration::from_secs(25),
        }
    }
}

#[derive(Debug, Deserialize)]
struct Envelope {
    token: String,
    #[serde(flatten)]
    op: ControlOp,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct TabInfo {
    pub target_id: String,
    pub profile: String,
    pub title: String,
    pub url: String,
    /// The tab the user sees.
    pub active: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Reply {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tabs: Option<Vec<TabInfo>>,
    /// Answer to `Ask`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approved: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub always: Option<bool>,
}

impl Reply {
    pub fn ok() -> Self {
        Self {
            ok: true,
            ..Self::default()
        }
    }

    pub fn err(message: impl Into<String>) -> Self {
        Self {
            error: Some(message.into()),
            ..Self::default()
        }
    }
}

/// A request on its way to the UI thread.
#[derive(Debug)]
pub struct ControlRequest {
    pub op: ControlOp,
    pub reply: mpsc::Sender<Reply>,
}

/// Compare without an early exit on the first differing byte.
fn same_token(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0, |acc, (x, y)| acc | (x ^ y))
            == 0
}

fn parse(line: &str, token: &str) -> Result<ControlOp, &'static str> {
    let env: Envelope = serde_json::from_str(line).map_err(|_| "malformed request")?;
    if same_token(&env.token, token) {
        Ok(env.op)
    } else {
        Err("unauthorized")
    }
}

fn serve(stream: TcpStream, token: &str, submit: &dyn Fn(ControlRequest) -> bool) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let mut line = String::new();
    if BufReader::new(read_half.take(MAX_LINE))
        .read_line(&mut line)
        .is_err()
    {
        return;
    }
    let reply = match parse(&line, token) {
        Err(e) => Reply::err(e),
        Ok(op) => {
            let limit = op.time_limit();
            let (tx, rx) = mpsc::channel();
            if submit(ControlRequest { op, reply: tx }) {
                rx.recv_timeout(limit)
                    .unwrap_or_else(|_| Reply::err("the desktop app did not answer"))
            } else {
                Reply::err("the desktop app is closing")
            }
        }
    };
    if let Ok(text) = serde_json::to_string(&reply) {
        let mut stream = stream;
        let _ = stream.write_all(format!("{text}\n").as_bytes());
    }
}

/// Start listening on a free loopback port. `submit` hands a request
/// to the UI thread and returns `false` once that is gone.
pub fn start(
    token: String,
    submit: impl Fn(ControlRequest) -> bool + Send + Sync + 'static,
) -> std::io::Result<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    let shared = std::sync::Arc::new((token, submit));
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let shared = std::sync::Arc::clone(&shared);
            std::thread::spawn(move || serve(stream, &shared.0, &shared.1));
        }
    });
    Ok(port)
}

/// Send one request to a running shell (used by a second launch).
pub fn send(port: u16, token: &str, op: &str) -> std::io::Result<()> {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    let body = serde_json::json!({ "token": token, "op": op });
    stream.write_all(format!("{body}\n").as_bytes())?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    if line.contains("\"ok\":true") {
        Ok(())
    } else {
        Err(std::io::Error::other("request refused"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exchange(port: u16, line: &str) -> serde_json::Value {
        let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        s.write_all(format!("{line}\n").as_bytes()).expect("write");
        let mut out = String::new();
        BufReader::new(s).read_line(&mut out).expect("read");
        serde_json::from_str(&out).expect("json")
    }

    #[test]
    fn answers_authorized_requests_and_refuses_the_rest() {
        let port = start("secret-token".into(), |req| {
            let reply = match req.op {
                ControlOp::Open {
                    profile,
                    private,
                    chat,
                } => Reply {
                    target_id: Some(format!("{profile}-{private}{chat}")),
                    ..Reply::ok()
                },
                _ => Reply::ok(),
            };
            req.reply.send(reply).is_ok()
        })
        .expect("start");
        let ok = exchange(
            port,
            r#"{"token":"secret-token","op":"open","profile":"agent","private":true}"#,
        );
        assert_eq!(ok["target_id"], "agent-true");
        let works = r#"{"token":"secret-token","op":"chat_works","chat":"c","working":true}"#;
        assert_eq!(exchange(port, works)["ok"], true);
        for bad in [
            r#"{"token":"secret-tokex","op":"list"}"#,
            r#"{"op":"list"}"#,
            r#"{"token":"secret-token","op":"format_disk"}"#,
            "not json",
        ] {
            assert_eq!(exchange(port, bad)["ok"], false, "{bad}");
        }
        assert!(send(port, "secret-token", "focus").is_ok());
        assert!(send(port, "wrong", "focus").is_err());
    }
}
