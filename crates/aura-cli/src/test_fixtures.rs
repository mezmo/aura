//! Shared test fixtures: `aura_events` overview types and terminal-output
//! helpers.

use aura_events::{AgentInfo, WorkerOverview};

/// Strip SGR sequences (`ESC[…m`) so layout assertions are theme-independent.
pub(crate) fn strip_sgr(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            for c2 in chars.by_ref() {
                if c2 == 'm' {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// [`strip_sgr`] over every line.
pub(crate) fn plain(lines: &[String]) -> Vec<String> {
    lines.iter().map(|l| strip_sgr(l)).collect()
}

pub(crate) fn worker(name: &str) -> WorkerOverview {
    WorkerOverview {
        name: name.to_string(),
        description: format!("{name} does work"),
        model: None,
    }
}

pub(crate) fn agent(id: &str, workers: Vec<WorkerOverview>) -> AgentInfo {
    AgentInfo {
        id: id.to_string(),
        instance_id: None,
        description: None,
        model: "gpt-4o".to_string(),
        workers,
        mcp_servers: None,
        tools: Vec::new(),
    }
}

/// An `AppConfig` for an HTTP-mode CLI against `http://localhost:8080`, with
/// every option off.
pub(crate) fn app_config() -> crate::config::AppConfig {
    crate::config::AppConfig {
        api_url: "http://localhost:8080".to_string(),
        api_key: None,
        model: None,
        system_prompt: None,
        query: None,
        resume: None,
        extra_headers: vec![],
        session_name_from_headers: None,
        force: false,
        enable_client_tools: false,
        enable_final_response_summary: false,
        style: None,
        pretty: false,
        log_file: None,
        telemetry: None,
        status_line_segments: None,
    }
}

/// An HTTP backend on the given path, for the server the given config's
/// `api_url` names.
pub(crate) fn http_backend(
    config: crate::config::AppConfig,
    turn_path: crate::chat_path::HttpTurnPath,
) -> crate::backend::http::HttpBackend {
    let api_url = crate::api::api_url::ApiUrl::parse(&config.api_url).expect("an http URL");
    crate::backend::http::HttpBackend::with_turn_path(config, api_url, turn_path)
}

/// A runtime client for the server the given config's `api_url` names.
pub(crate) fn runtime_client(
    config: crate::config::AppConfig,
) -> crate::api::runtime::RuntimeClient {
    let api_url = crate::api::api_url::ApiUrl::parse(&config.api_url).expect("an http URL");
    crate::api::runtime::RuntimeClient::new(config, api_url)
}

/// Serves each body as an SSE response to the next connection, and records
/// each request line.
pub(crate) async fn serve_sse_bodies(
    bodies: Vec<String>,
) -> (
    std::net::SocketAddr,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a local port");
    let address = listener.local_addr().expect("an address");
    let request_lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = std::sync::Arc::clone(&request_lines);
    tokio::spawn(async move {
        for body in bodies {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut request = vec![0_u8; 4096];
            let read = socket.read(&mut request).await.unwrap_or(0);
            let request = String::from_utf8_lossy(&request[..read]).to_string();
            seen.lock()
                .expect("the request lines")
                .push(request.lines().next().unwrap_or_default().to_owned());
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    });
    (address, request_lines)
}

/// One canned response for [`serve_responses`] to send.
pub(crate) struct CannedResponse {
    status: u16,
    content_type: &'static str,
    body: String,
    /// Whether the connection stays open after the body, like a live event
    /// stream.
    stays_open: bool,
}

impl CannedResponse {
    pub(crate) fn json(status: u16, body: serde_json::Value) -> Self {
        Self {
            status,
            content_type: "application/json",
            body: body.to_string(),
            stays_open: false,
        }
    }

    pub(crate) fn sse(body: String) -> Self {
        Self {
            status: 200,
            content_type: "text/event-stream",
            body,
            stays_open: false,
        }
    }

    pub(crate) fn sse_left_open(body: String) -> Self {
        Self {
            stays_open: true,
            ..Self::sse(body)
        }
    }
}

/// A request [`serve_responses`] answered: its request line and its body.
#[derive(Debug, Clone)]
pub(crate) struct ReceivedRequest {
    pub(crate) line: String,
    pub(crate) body: String,
}

/// Answers each new connection with the next response in the list, and
/// records each request.
pub(crate) async fn serve_responses(
    responses: Vec<CannedResponse>,
) -> (
    std::net::SocketAddr,
    std::sync::Arc<std::sync::Mutex<Vec<ReceivedRequest>>>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a local port");
    let address = listener.local_addr().expect("an address");
    let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = std::sync::Arc::clone(&received);
    tokio::spawn(async move {
        for response in responses {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let seen = std::sync::Arc::clone(&seen);
            tokio::spawn(async move {
                let request = read_request(&mut socket).await;
                seen.lock().expect("the requests").push(request);
                let reason = if response.status < 300 {
                    "OK"
                } else {
                    "Refused"
                };
                let head = if response.stays_open {
                    format!(
                        "HTTP/1.1 {} {reason}\r\ncontent-type: {}\r\n\r\n",
                        response.status, response.content_type
                    )
                } else {
                    format!(
                        "HTTP/1.1 {} {reason}\r\ncontent-type: {}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        response.status,
                        response.content_type,
                        response.body.len()
                    )
                };
                let _ = socket
                    .write_all(format!("{head}{}", response.body).as_bytes())
                    .await;
                if response.stays_open {
                    // Keep the connection open until the client closes it.
                    let mut rest = [0_u8; 64];
                    while matches!(socket.read(&mut rest).await, Ok(read) if read > 0) {}
                } else {
                    let _ = socket.shutdown().await;
                }
            });
        }
    });
    (address, received)
}

/// Reads one request: its head, then as much body as its `content-length`
/// says.
async fn read_request(socket: &mut tokio::net::TcpStream) -> ReceivedRequest {
    use tokio::io::AsyncReadExt;
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 4096];
    while let Ok(read) = socket.read(&mut chunk).await {
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..read]);
        let text = String::from_utf8_lossy(&bytes);
        if let Some(head_end) = text.find("\r\n\r\n") {
            let length = text[..head_end]
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            if bytes.len() >= head_end + 4 + length {
                break;
            }
        }
    }
    let text = String::from_utf8_lossy(&bytes).to_string();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    ReceivedRequest {
        line: head.lines().next().unwrap_or_default().to_owned(),
        body: body.to_owned(),
    }
}

/// Builders for the messages of a session's event stream.
pub(crate) mod session_events {
    use serde_json::json;

    /// One recorded event of the session `cs_1:solo:0`, as an SSE message.
    pub(crate) fn frame(seq: u64, run: Option<&str>, payload: serde_json::Value) -> String {
        let event = json!({
            "session_id": "cs_1:solo:0",
            "run_id": run,
            "id": format!("0193b1a0-0000-7000-8000-{seq:012}"),
            "seq": seq,
            "at": 1_765_195_200_000_u64,
            "payload": payload,
        });
        format!("data: {event}\n\n")
    }

    pub(crate) fn lifecycle(event: serde_json::Value) -> serde_json::Value {
        json!({ "kind": "lifecycle", "event": event })
    }

    pub(crate) fn started(prompt: &str) -> serde_json::Value {
        lifecycle(json!({ "type": "started", "agent": "solo", "prompt": prompt }))
    }

    pub(crate) fn finished() -> serde_json::Value {
        lifecycle(json!({
            "type": "finished", "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2,
        }))
    }

    pub(crate) fn text_delta(content: &str) -> serde_json::Value {
        json!({
            "kind": "agent",
            "event": {
                "agent": { "agent_id": "main" },
                "payload": { "type": "text_delta", "content": content }
            }
        })
    }
}
