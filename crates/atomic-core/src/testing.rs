// SPDX-License-Identifier: Apache-2.0

//! A scripted fake model, for tests that need a model without a provider.
//!
//! [`FakeModel`] serves an OpenAI-compatible API on a loopback port and
//! answers each model call with the next entry of its script: a text reply, a
//! tool call or an HTTP error. [`FakeModel::respond`] answers by what each
//! call asks instead, for tests whose calls come in no fixed order, such as a
//! crash suite whose killed steps run again. It speaks the streaming Responses API, which
//! drives a real Codex thread deterministically, and the non-streaming
//! Responses and Chat Completions calls a lite atom makes, and lists one
//! model, `synthetic`, at Ollama's `GET /api/tags`. It counts and
//! records every call, so durability and repair tests can assert exactly how
//! many model calls were made.

use crate::codex::{ThreadReport, TurnSpec};
use crate::runtime::CodexRuntime;
use crate::typed::AtomError;
use crate::usage::Metering;
use serde_json::{Value, json};
use std::future::Future;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[cfg(unix)]
pub mod npm_registry;
#[cfg(unix)]
pub mod stock;

/// One scripted reply.
#[derive(Clone, Debug, PartialEq)]
pub enum Reply {
    /// An assistant message with this text.
    Text(String),
    /// A function call to the named tool with these arguments.
    Tool {
        /// The tool's name.
        name: String,
        /// Its arguments.
        arguments: Value,
    },
    /// Several function calls in one response, each `(call id, tool name,
    /// arguments)`, in order. Streamed only, on a Responses call.
    Calls(Vec<(String, String, Value)>),
    /// A function call to a tool of the named MCP server, as Codex lists
    /// it to the model: by its own name, in the server's namespace,
    /// `mcp__<server>`.
    McpTool {
        /// The MCP server's name, such as `atomic`.
        server: String,
        /// The tool's name.
        name: String,
        /// Its arguments.
        arguments: Value,
    },
    /// An HTTP error with this status and body.
    Http {
        /// The status code.
        status: u16,
        /// The response body.
        body: String,
    },
    /// An assistant message with this text, and no usage reported.
    WithoutUsage(String),
    /// This JSON as the whole body of a 200 response, for a non-streaming
    /// call.
    Json(Value),
    /// A streamed answer that begins with this text and breaks off before
    /// it completes, as a dropped connection leaves it: no usage, and no
    /// completion. Answered only on a streaming Responses call.
    Broken(String),
    /// This reply, held until `file` exists: a test creates it to let the
    /// answer go, so it orders the call against something else it watches.
    Gated {
        /// The file whose existence releases the answer.
        file: std::path::PathBuf,
        /// The answer.
        reply: Box<Reply>,
    },
    /// This reply, sent once this long has passed.
    Delayed {
        /// How long to wait before answering.
        after: std::time::Duration,
        /// The answer.
        reply: Box<Reply>,
    },
}

/// Picks the reply to one model call from its request body.
type Responder = Arc<dyn Fn(&Value) -> Reply + Send + Sync>;

#[derive(Default)]
struct State {
    script: Vec<Reply>,
    responder: Option<Responder>,
    requests: Vec<Value>,
    paths: Vec<String>,
    headers: Vec<Vec<(String, String)>>,
    every: Vec<(String, String)>,
}

/// A running fake model. It stops when dropped.
pub struct FakeModel {
    port: u16,
    tls: bool,
    state: Arc<Mutex<State>>,
    task: tokio::task::JoinHandle<()>,
}

/// The certificate authority that issued the certificate
/// [`FakeModel::start_tls`] serves, for `127.0.0.1` and `localhost`. It is
/// for tests on loopback only: the key of the certificate it issued is in
/// this file. A Codex client trusts it when `CODEX_CA_CERTIFICATE` names a
/// file holding it (see [`test_ca_file`]).
pub const TEST_CA_PEM: &str = "-----BEGIN CERTIFICATE-----
MIIBmTCCAT+gAwIBAgIUPbtbd6jqS1N+j+A0TlgtWUUryscwCgYIKoZIzj0EAwIw
GTEXMBUGA1UEAwwOYXRvbWljIHRlc3QgQ0EwIBcNMjYxMTI5MDYxMTI3WhgPMjEy
NjExMDUwNjExMjdaMBkxFzAVBgNVBAMMDmF0b21pYyB0ZXN0IENBMFkwEwYHKoZI
zj0CAQYIKoZIzj0DAQcDQgAEfdoKixY5aOzlXBF2ZZ2xDrlEXKqcL5BkWH8b0BXo
KIFq6FbdebsL4bVxRvwlFnP0LbaCqwGMi8tBPi+iLOJA56NjMGEwHQYDVR0OBBYE
FB8G6Tabp9/7jGaMDeH+rXfALofBMB8GA1UdIwQYMBaAFB8G6Tabp9/7jGaMDeH+
rXfALofBMA8GA1UdEwEB/wQFMAMBAf8wDgYDVR0PAQH/BAQDAgEGMAoGCCqGSM49
BAMCA0gAMEUCIQCvME/Zxs7uR3QT2xerG5d9hewug/7W0EjPvYJTlDITMAIgTbMs
W/FxAqXd5eeqa4jWwdT7LUqzg5UEpfbh4kv2O8U=
-----END CERTIFICATE-----
";

/// The loopback certificate [`FakeModel::start_tls`] serves, issued by
/// [`TEST_CA_PEM`].
const TEST_SERVER_CERT_PEM: &str = "-----BEGIN CERTIFICATE-----
MIIBxDCCAWqgAwIBAgIUWaIONU+BwCLe7k3O06IcmC+NRIEwCgYIKoZIzj0EAwIw
GTEXMBUGA1UEAwwOYXRvbWljIHRlc3QgQ0EwIBcNMjYxMTI5MDYxMTI3WhgPMjEy
NjExMDUwNjExMjdaMBQxEjAQBgNVBAMMCWxvY2FsaG9zdDBZMBMGByqGSM49AgEG
CCqGSM49AwEHA0IABMX9VMAvM+ZUyWfnXPwKhQfX4MusvjK6Gy4E9DcNQMbC+qDP
O/HBDBWnH44lj6kxu0hb0p4429sHOXg1T+OimdqjgZIwgY8wDAYDVR0TAQH/BAIw
ADAOBgNVHQ8BAf8EBAMCB4AwEwYDVR0lBAwwCgYIKwYBBQUHAwEwGgYDVR0RBBMw
EYcEfwAAAYIJbG9jYWxob3N0MB0GA1UdDgQWBBTU7JCg4DPOUqBCPCIatXIiTSt5
mTAfBgNVHSMEGDAWgBQfBuk2m6ff+4xmjA3h/q13wC6HwTAKBggqhkjOPQQDAgNI
ADBFAiEAqk0XOQGcB+eYXWEx8oPHDwpzgnLzHZkv43+e+FjzjNwCICjIn0hCFv3e
Kx2WfEjvC10X+wpf3hvzFH2/fEHt7qQZ
-----END CERTIFICATE-----
";

/// That certificate's key, which is in this file and so protects nothing.
const TEST_SERVER_KEY_PEM: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgY3LC8wW7oB8FGRT7
GX0hEzYUosTFn+gcmLmmjwQvzy+hRANCAATF/VTALzPmVMln51z8CoUH1+DLrL4y
uhsuBPQ3DUDGwvqgzzvxwQwVpx+OJY+pMbtIW9KeONvbBzl4NU/jopna
-----END PRIVATE KEY-----
";

/// Run the ignored test `test` (its full path) of this test binary in a
/// process of its own, with `CODEX_CA_CERTIFICATE` naming [`test_ca_file`]
/// and `env` besides, and panic unless that one test passes. Every Codex
/// client of a process reads the variable as it is built, so it is set only
/// where one test runs alone, never changed under another's feet.
pub fn run_trusting_test_ca(test: &str, env: &[(&str, &str)]) {
    let ca = test_ca_file().expect("the test CA's file");
    let ca = ca.to_str().expect("the test CA's path").to_owned();
    let mut all = vec![("CODEX_CA_CERTIFICATE", ca.as_str())];
    all.extend_from_slice(env);
    run_test_in_own_process(test, &all);
}

/// Run the ignored test `test` (its full path) of this test binary in a
/// process of its own, with `env`, and panic unless that one test passes.
pub fn run_test_in_own_process(test: &str, env: &[(&str, &str)]) {
    let env: Vec<(&str, &std::ffi::OsStr)> = env
        .iter()
        .map(|(name, value)| (*name, std::ffi::OsStr::new(*value)))
        .collect();
    run_test_in_own_process_with(test, &[], &env);
}

/// [`run_test_in_own_process`], with the variables `removed` taken out of
/// the child's environment before `env` is added, and values that need not
/// be text.
pub fn run_test_in_own_process_with(
    test: &str,
    removed: &[&str],
    env: &[(&str, &std::ffi::OsStr)],
) {
    let mut command =
        std::process::Command::new(std::env::current_exe().expect("this test binary"));
    command.args([
        "--ignored",
        "--exact",
        test,
        "--nocapture",
        "--test-threads=1",
    ]);
    for name in removed {
        command.env_remove(name);
    }
    let out = command
        .envs(env.iter().copied())
        .output()
        .expect("run the test in a process of its own");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("test result: ok. 1 passed"),
        "{test} in its own process: {}\nstdout: {stdout}\nstderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A file holding [`TEST_CA_PEM`], written once for the process in its
/// temporary directory.
pub fn test_ca_file() -> std::io::Result<std::path::PathBuf> {
    static WRITTEN: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    if let Some(path) = WRITTEN.get() {
        return Ok(path.clone());
    }
    let path = std::env::temp_dir().join(format!("atomic-test-ca-{}.pem", std::process::id()));
    std::fs::write(&path, TEST_CA_PEM)?;
    Ok(WRITTEN.get_or_init(|| path).clone())
}

impl FakeModel {
    /// Start serving `script` on a free loopback port. Once the script is used
    /// up, every further request gets the text "Synthetic reply.".
    pub async fn start(script: Vec<Reply>) -> std::io::Result<Self> {
        Self::listen(State {
            script,
            ..State::default()
        })
        .await
    }

    /// Start serving on a free loopback port, answering each model call with
    /// what `responder` returns for its request body.
    pub async fn respond(
        responder: impl Fn(&Value) -> Reply + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        Self::listen(State {
            responder: Some(Arc::new(responder)),
            ..State::default()
        })
        .await
    }

    /// [`FakeModel::start`], over HTTPS with a certificate from
    /// [`TEST_CA_PEM`]: for a client that will only reach its backend over
    /// HTTPS, as Codex's app-server reaches the backend of a ChatGPT sign-in.
    pub async fn start_tls(script: Vec<Reply>) -> std::io::Result<Self> {
        use tokio_rustls::rustls;
        use tokio_rustls::rustls::pki_types::pem::PemObject;
        let invalid = |e: &dyn std::fmt::Display| std::io::Error::other(e.to_string());
        let certs =
            rustls::pki_types::CertificateDer::pem_slice_iter(TEST_SERVER_CERT_PEM.as_bytes())
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| invalid(&e))?;
        let key = rustls::pki_types::PrivateKeyDer::from_pem_slice(TEST_SERVER_KEY_PEM.as_bytes())
            .map_err(|e| invalid(&e))?;
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|e| invalid(&e))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| invalid(&e))?;
        Self::listen_with(
            State {
                script,
                ..State::default()
            },
            Some(tokio_rustls::TlsAcceptor::from(Arc::new(config))),
        )
        .await
    }

    async fn listen(state: State) -> std::io::Result<Self> {
        Self::listen_with(state, None).await
    }

    async fn listen_with(
        state: State,
        tls: Option<tokio_rustls::TlsAcceptor>,
    ) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let state = Arc::new(Mutex::new(state));
        let shared = state.clone();
        let secure = tls.is_some();
        let task = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let state = shared.clone();
                let tls = tls.clone();
                tokio::spawn(async move {
                    let _ = match tls {
                        Some(tls) => match tls.accept(socket).await {
                            Ok(mut socket) => serve(&mut socket, &state).await,
                            Err(e) => Err(e),
                        },
                        None => serve(&mut socket, &state).await,
                    };
                });
            }
        });
        Ok(Self {
            port,
            tls: secure,
            state,
            task,
        })
    }

    /// The base URL to give a client: `http://127.0.0.1:<port>/v1`, or
    /// `https://…` for [`FakeModel::start_tls`].
    pub fn base_url(&self) -> String {
        let scheme = if self.tls { "https" } else { "http" };
        format!("{scheme}://127.0.0.1:{}/v1", self.port)
    }

    /// How many model calls (`POST …/responses` or `…/chat/completions`)
    /// were made.
    pub fn calls(&self) -> usize {
        self.state.lock().map(|s| s.requests.len()).unwrap_or(0)
    }

    /// The body of every model call, in order.
    pub fn requests(&self) -> Vec<Value> {
        self.state
            .lock()
            .map(|s| s.requests.clone())
            .unwrap_or_default()
    }

    /// Every request it received, model call or not, as method and path,
    /// in order.
    pub fn every_request(&self) -> Vec<(String, String)> {
        self.state
            .lock()
            .map(|s| s.every.clone())
            .unwrap_or_default()
    }

    /// The request headers of every model call, in order, names lowercased.
    pub fn headers(&self) -> Vec<Vec<(String, String)>> {
        self.state
            .lock()
            .map(|s| s.headers.clone())
            .unwrap_or_default()
    }

    /// The path of every model call, in order, such as `/v1/responses`.
    pub fn paths(&self) -> Vec<String> {
        self.state
            .lock()
            .map(|s| s.paths.clone())
            .unwrap_or_default()
    }
}

impl Drop for FakeModel {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Read one HTTP/1.1 request and answer it.
async fn serve<S>(socket: &mut S, state: &Mutex<State>) -> std::io::Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    loop {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if socket.read(&mut byte).await? == 0 {
                return Ok(());
            }
            head.push(byte[0]);
        }
        let head = String::from_utf8_lossy(&head).into_owned();
        let mut lines = head.lines();
        let request_line = lines.next().unwrap_or_default().to_owned();
        let headers: Vec<(String, String)> = head
            .lines()
            .skip(1)
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_owned()))
            .collect();
        let length: usize = lines
            .filter_map(|l| l.split_once(':'))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
            .and_then(|(_, v)| v.trim().parse().ok())
            .unwrap_or(0);
        let mut body = vec![0u8; length];
        socket.read_exact(&mut body).await?;
        let mut parts = request_line.split_whitespace();
        let (method, path) = (
            parts.next().unwrap_or_default(),
            parts.next().unwrap_or_default(),
        );
        let path = path.split('?').next().unwrap_or_default();
        if let Ok(mut s) = state.lock() {
            s.every.push((method.to_owned(), path.to_owned()));
        }

        let chat = path.ends_with("/chat/completions");
        let (status, content_type, text) = if method == "GET" && path == "/api/tags" {
            // What a local Ollama lists, so a test can stand it in for one.
            (
                "200 OK".to_owned(),
                "application/json",
                json!({"models": [{"name": "synthetic", "model": "synthetic"}]}).to_string(),
            )
        } else if method == "GET" && path.ends_with("/accounts/check") {
            // What ChatGPT's backend answers when Codex's app-server looks up
            // the workspace a sign-in routes to: the account the request is
            // for, with no routing of its own.
            let account = headers
                .iter()
                .find(|(k, _)| k == "chatgpt-account-id")
                .map(|(_, v)| v.clone())
                .unwrap_or_default();
            (
                "200 OK".to_owned(),
                "application/json",
                json!({
                    "accounts": [{
                        "id": account,
                        "workspace_backend_origin": "NO_CONSTRAINT",
                        "account_routing_override": "NO_CONSTRAINT",
                    }],
                    "account_ordering": [account],
                    "default_account_id": account,
                })
                .to_string(),
            )
        } else if method == "POST" && (chat || path.ends_with("/responses")) {
            let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let reply = match state.lock() {
                Ok(mut s) => {
                    let index = s.requests.len();
                    s.requests.push(request.clone());
                    s.paths.push(path.to_owned());
                    s.headers.push(headers.clone());
                    match &s.responder {
                        Some(respond) => Some(respond(&request)),
                        None => s.script.get(index).cloned(),
                    }
                }
                Err(_) => None,
            };
            let mut reply = reply.unwrap_or_else(|| Reply::Text("Synthetic reply.".into()));
            loop {
                match reply {
                    Reply::Delayed { after, reply: then } => {
                        tokio::time::sleep(after).await;
                        reply = *then;
                    }
                    Reply::Gated { file, reply: then } => {
                        while !file.exists() {
                            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                        }
                        reply = *then;
                    }
                    answer => {
                        reply = answer;
                        break;
                    }
                }
            }
            let streaming = request.get("stream").and_then(Value::as_bool) != Some(false);
            match &reply {
                Reply::Json(body) => ("200 OK".to_owned(), "application/json", body.to_string()),
                Reply::Http { status, body } => {
                    (format!("{status} Error"), "application/json", body.clone())
                }
                _ if chat => (
                    "200 OK".to_owned(),
                    "application/json",
                    chat_completion(&request, &reply).to_string(),
                ),
                _ if streaming => (
                    "200 OK".to_owned(),
                    "text/event-stream",
                    stream(&request, &reply),
                ),
                _ => (
                    "200 OK".to_owned(),
                    "application/json",
                    completed(&request, &reply).to_string(),
                ),
            }
        } else {
            (
                "404 Not Found".to_owned(),
                "application/json",
                "{}".to_owned(),
            )
        };
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n{text}",
            text.len()
        );
        socket.write_all(response.as_bytes()).await?;
        socket.flush().await?;
    }
}

fn model_of(request: &Value) -> &str {
    request
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("synthetic")
}

/// The Responses API's output item for one reply.
fn output_item(reply: &Reply) -> Value {
    match reply {
        Reply::Text(text) | Reply::WithoutUsage(text) | Reply::Broken(text) => json!({
            "type": "message", "id": "msg_synthetic", "role": "assistant", "status": "completed",
            "content": [{"type": "output_text", "text": text, "annotations": []}]
        }),
        Reply::Tool { name, arguments } => json!({
            "type": "function_call", "id": "fc_synthetic", "call_id": "call_synthetic",
            "name": name, "arguments": arguments.to_string(), "status": "completed"
        }),
        Reply::McpTool {
            server,
            name,
            arguments,
        } => json!({
            "type": "function_call", "id": "fc_synthetic", "call_id": "call_synthetic",
            "namespace": format!("mcp__{server}"), "name": name,
            "arguments": arguments.to_string(), "status": "completed"
        }),
        Reply::Http { .. }
        | Reply::Delayed { .. }
        | Reply::Gated { .. }
        | Reply::Json(_)
        | Reply::Calls(_) => Value::Null,
    }
}

/// The output items of one reply: several for [`Reply::Calls`], else one.
fn output_items(reply: &Reply) -> Vec<Value> {
    match reply {
        Reply::Calls(calls) => calls
            .iter()
            .enumerate()
            .map(|(i, (call_id, name, arguments))| {
                json!({
                    "type": "function_call", "id": format!("fc_synthetic_{i}"),
                    "call_id": call_id, "name": name, "arguments": arguments.to_string(),
                    "status": "completed"
                })
            })
            .collect(),
        reply => vec![output_item(reply)],
    }
}

/// A completed Responses API response for one reply, as a non-streaming call
/// returns it.
fn completed(request: &Value, reply: &Reply) -> Value {
    let mut done = json!({
        "id": "resp_synthetic", "object": "response", "status": "completed",
        "model": model_of(request), "output": output_items(reply),
        "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}
    });
    if let (Reply::WithoutUsage(_), Some(d)) = (reply, done.as_object_mut()) {
        d.remove("usage");
    }
    done
}

/// A Chat Completions response for one reply.
fn chat_completion(request: &Value, reply: &Reply) -> Value {
    let message = match reply {
        Reply::Tool { name, arguments } => json!({
            "role": "assistant", "content": null,
            "tool_calls": [{"id": "call_synthetic", "type": "function",
                            "function": {"name": name, "arguments": arguments.to_string()}}]
        }),
        // Chat Completions has no namespaces: the call names the tool in
        // Codex's flat form for MCP tools, `mcp__<server>__<tool>`.
        Reply::McpTool {
            server,
            name,
            arguments,
        } => json!({
            "role": "assistant", "content": null,
            "tool_calls": [{"id": "call_synthetic", "type": "function",
                            "function": {"name": format!("mcp__{server}__{name}"),
                                         "arguments": arguments.to_string()}}]
        }),
        Reply::Text(text) | Reply::WithoutUsage(text) | Reply::Broken(text) => {
            json!({"role": "assistant", "content": text})
        }
        Reply::Http { .. }
        | Reply::Delayed { .. }
        | Reply::Gated { .. }
        | Reply::Json(_)
        | Reply::Calls(_) => Value::Null,
    };
    let mut done = json!({
        "id": "chatcmpl_synthetic", "object": "chat.completion", "model": model_of(request),
        "choices": [{"index": 0, "message": message, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
    });
    if let (Reply::WithoutUsage(_), Some(d)) = (reply, done.as_object_mut()) {
        d.remove("usage");
    }
    done
}

/// The Responses API's server-sent events for one reply.
fn stream(request: &Value, reply: &Reply) -> String {
    if let Reply::Broken(text) = reply {
        // Begun, with some of its text, and never completed.
        let mut response = completed(request, reply);
        response["status"] = json!("in_progress");
        response["output"] = json!([]);
        if let Some(r) = response.as_object_mut() {
            r.remove("usage");
        }
        let item = json!({"type": "message", "id": "msg_synthetic", "role": "assistant",
                          "status": "in_progress", "content": []});
        return [
            (
                "response.created",
                json!({"type": "response.created", "response": response}),
            ),
            (
                "response.output_item.added",
                json!({"type": "response.output_item.added", "output_index": 0, "item": item}),
            ),
            (
                "response.output_text.delta",
                json!({"type": "response.output_text.delta", "item_id": "msg_synthetic",
                       "output_index": 0, "content_index": 0, "delta": text}),
            ),
        ]
        .iter()
        .map(|(name, data)| format!("event: {name}\ndata: {data}\n\n"))
        .collect();
    }
    let done = completed(request, reply);
    let mut response = done.clone();
    response["status"] = json!("in_progress");
    response["output"] = json!([]);
    if let Some(r) = response.as_object_mut() {
        r.remove("usage");
    }
    let mut events = vec![(
        "response.created",
        json!({"type": "response.created", "response": response}),
    )];
    for (i, item) in output_items(reply).into_iter().enumerate() {
        events.push((
            "response.output_item.added",
            json!({"type": "response.output_item.added", "output_index": i, "item": item}),
        ));
        events.push((
            "response.output_item.done",
            json!({"type": "response.output_item.done", "output_index": i, "item": item}),
        ));
    }
    events.push((
        "response.completed",
        json!({"type": "response.completed", "response": done}),
    ));
    events
        .iter()
        .map(|(name, data)| format!("event: {name}\ndata: {data}\n\n"))
        .collect()
}

/// Run `f` on a runtime like the one Codex's entry point builds: worker
/// threads with 16 MiB stacks, which Codex's turn needs.
pub fn on_codex_runtime<F: std::future::Future<Output = ()> + Send + 'static>(f: F) {
    on_codex_runtime_with(move || f);
}

/// Construct a fixture future inside the same large-stack thread that drives it.
pub fn on_codex_runtime_with<F, Fut>(build: F)
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()>,
{
    const STACK: usize = 16 * 1024 * 1024;
    let result = std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(move || {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_stack_size(STACK)
                .enable_all()
                .build()
                .map(|rt| rt.block_on(build()))
        })
        .map(|t| t.join());
    match result {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(e))) => panic!("could not build the runtime: {e}"),
        Ok(Err(panic)) => std::panic::resume_unwind(panic),
        Err(e) => panic!("could not start the thread: {e}"),
    }
}

/// Run a renderer fixture on one hosted thread and execution workspace.
///
/// The first turn uses the runtime's meter. After each settled turn, the
/// callback receives the completed turn's identity and cumulative report.
/// Each follow-up supplies its prompt, output schema and freshly bound meter.
/// The thread keeps the workspace and policy established by the first turn.
pub async fn run_hosted_renderer_conversation<F, Fut>(
    runtime: &CodexRuntime,
    backend: &atomic_exec::Backend,
    first: &TurnSpec,
    mut next: F,
) -> Result<(String, ThreadReport), AtomError>
where
    F: FnMut(String, ThreadReport) -> Fut,
    Fut: Future<Output = Option<(TurnSpec, Metering)>>,
{
    crate::runtime::run_conversation_with_reports(runtime, backend, first, move |answer, report| {
        next(answer, report.clone())
    })
    .await
}

/// Exact durable identity of the completed turn that precedes a retry.
#[cfg(all(unix, feature = "cold-retry-spike"))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedForkAnchor {
    /// The thread recorded in the committed checkpoint.
    pub thread_id: String,
    /// The completed turn recorded in that thread.
    pub turn_id: String,
    /// The original host's client input identity for the completed turn.
    pub input_id: String,
}

/// The durable request bound to the real grant at the Codex handling boundary.
#[cfg(all(unix, feature = "cold-retry-spike"))]
#[derive(Debug)]
pub struct RetainedDispatchWitness {
    /// Durable request ID.
    pub request: String,
    /// Paid attempt number.
    pub attempt: i64,
    /// Exact managed Codex thread.
    pub thread_id: String,
    /// Exact Codex client input ID.
    pub input_id: String,
}

/// Pause a fixture at the first real retained grant. The callback only
/// orders the test. The original one-use grant still makes the decision.
#[cfg(all(unix, feature = "cold-retry-spike"))]
pub fn gate_retained_dispatch<F, Fut>(meter: Metering, gate: F) -> Metering
where
    F: FnOnce(RetainedDispatchWitness) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    use crate::usage::{Call, Meter, MeterError, MeterFuture, Outcome, Ticket, TurnDispatchGrant};

    struct GatedMeter<F> {
        original: Arc<dyn Meter>,
        gate: Mutex<Option<F>>,
    }

    impl<F, Fut> Meter for GatedMeter<F>
    where
        F: FnOnce(RetainedDispatchWitness) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        fn admit(&self, call: Call) -> MeterFuture<'_, Ticket> {
            self.original.admit(call)
        }

        fn before_turn_dispatch<'a>(
            &'a self,
            ticket: &'a Ticket,
            thread_id: &'a str,
            input_id: &'a str,
            known_unsent_retry: bool,
        ) -> MeterFuture<'a, ()> {
            self.original
                .before_turn_dispatch(ticket, thread_id, input_id, known_unsent_retry)
        }

        fn before_recorded_fork<'a>(
            &'a self,
            thread_id: &'a str,
            turn_id: &'a str,
            input_id: &'a str,
        ) -> MeterFuture<'a, ()> {
            self.original
                .before_recorded_fork(thread_id, turn_id, input_id)
        }

        fn turn_dispatch_grant(
            &self,
            ticket: &Ticket,
            thread_id: &str,
            input_id: &str,
        ) -> Result<Option<TurnDispatchGrant>, MeterError> {
            let grant = self
                .original
                .turn_dispatch_grant(ticket, thread_id, input_id)?;
            let Some(grant) = grant else { return Ok(None) };
            let Some(gate) = self.gate.lock().expect("retained fixture gate").take() else {
                return Ok(Some(grant));
            };
            let witness = RetainedDispatchWitness {
                request: ticket.request.clone(),
                attempt: ticket.attempt,
                thread_id: thread_id.to_owned(),
                input_id: input_id.to_owned(),
            };
            Ok(Some(Box::new(move || {
                Box::pin(async move {
                    gate(witness).await;
                    grant().await
                })
            })))
        }

        fn settle(&self, ticket: Ticket, outcome: Outcome) -> MeterFuture<'_, ()> {
            self.original.settle(ticket, outcome)
        }

        fn progress<'a>(&'a self, ticket: &'a Ticket, outcome: Outcome) -> MeterFuture<'a, ()> {
            self.original.progress(ticket, outcome)
        }
    }

    Metering::new(Arc::new(GatedMeter {
        original: meter.into_fixture_meter(),
        gate: Mutex::new(Some(gate)),
    }))
}

/// Run a test conversation with Codex's own local thread store. An anchor
/// forks the exact completed boundary with the host's runtime configuration.
/// The fixture supplies the frozen policy, isolated checkout, and guarded
/// meter. The records directory is inside its denied private state.
#[cfg(all(unix, feature = "cold-retry-spike"))]
pub async fn run_retained_renderer_conversation<F, Fut>(
    runtime: &CodexRuntime,
    backend: &atomic_exec::Backend,
    first: &TurnSpec,
    after: Option<&RecordedForkAnchor>,
    mut next: F,
) -> Result<(String, ThreadReport), AtomError>
where
    F: FnMut(String, ThreadReport) -> Fut,
    Fut: Future<Output = Option<(TurnSpec, Metering)>>,
{
    let start = crate::codex::ConversationStart::Retained(after.cloned());
    crate::runtime::run_conversation_at(runtime, backend, first, start, move |answer, report| {
        next(answer, report.clone())
    })
    .await
}

/// Locate the existing private Codex records directory used by this fixture.
#[cfg(all(unix, feature = "cold-retry-spike"))]
pub fn retained_renderer_records(runtime: &CodexRuntime) -> anyhow::Result<std::path::PathBuf> {
    crate::codex::retained_renderer_records(&runtime.guard, &runtime.endpoint)
}

/// Inspect an exact input in a private retained store after reopening it
/// without following or cold-resuming its hosted thread.
#[cfg(all(unix, feature = "cold-retry-spike"))]
pub async fn observe_retained_renderer_turn(
    runtime: &CodexRuntime,
    thread_id: &str,
    input_id: &str,
) -> anyhow::Result<Option<crate::codex::HostedTurnObservation>> {
    crate::codex::observe_retained_renderer_turn(runtime, thread_id, input_id).await
}

/// Exact interrupted input observed after its owned fixture process died.
#[cfg(all(unix, feature = "cold-retry-spike"))]
#[derive(Debug)]
pub struct VerifiedInterruptedTurn(crate::codex::HostedTurnObservation);

#[cfg(all(unix, feature = "cold-retry-spike"))]
impl VerifiedInterruptedTurn {
    /// The source thread.
    pub fn thread_id(&self) -> &str {
        &self.0.thread_id
    }

    /// The exact user input previously handed off.
    pub fn input_id(&self) -> &str {
        &self.0.input_id
    }

    /// The interrupted turn that contained that input.
    pub fn turn_id(&self) -> &str {
        &self.0.turn_id
    }
}

/// Verify an interrupted turn after the fixture's owning supervisor reaped
/// the original host and fenced its sandbox work. The caller owns correlation
/// of the child with the previous claim and this same private Codex home.
#[cfg(all(unix, feature = "cold-retry-spike"))]
pub async fn verify_reaped_renderer_interrupt(
    runtime: &CodexRuntime,
    holder: &mut std::process::Child,
    thread_id: &str,
    input_id: &str,
) -> anyhow::Result<VerifiedInterruptedTurn> {
    use anyhow::Context as _;
    use std::os::unix::process::ExitStatusExt as _;

    let status = holder
        .try_wait()?
        .context("the fixture holder has not exited")?;
    anyhow::ensure!(
        status.signal() == Some(libc::SIGKILL),
        "the fixture holder was not reaped after SIGKILL"
    );
    let observed = observe_retained_renderer_turn(runtime, thread_id, input_id)
        .await?
        .context("the retained store has no exact dispatched input")?;
    anyhow::ensure!(
        observed.status == crate::codex::HostedTurnStatus::Interrupted,
        "the retained input has no exact interrupted turn"
    );
    Ok(VerifiedInterruptedTurn(observed))
}

/// `backend` with nothing denied to its workspaces' commands, and in every
/// other way the same backend, for tests whose
/// Codex turns run without Codex's Linux sandbox helper
/// ([`crate::codex::CodexPaths::without_helpers`]). Atomic refuses such a
/// turn on Linux when its workspace has paths to deny, the backend's scratch
/// directories, since only the helper can deny them. A test that uses this
/// gives that denial up, and its turns' commands may read other attempts'
/// scratch directories; the tests that run turns with the helper show the
/// denial holds. This module is built only for tests (the `fake-model`
/// feature, which only dev-dependencies enable), so no atomic binary can
/// reach it.
pub fn denying_nothing(backend: atomic_exec::Backend) -> atomic_exec::Backend {
    atomic_exec::Backend::connect(DenyingNothing(backend))
        .expect("a connected backend states what it stated before")
}

/// See [`denying_nothing`].
struct DenyingNothing(atomic_exec::Backend);

impl atomic_exec::ExecutionBackend for DenyingNothing {
    fn connect(&self) -> Result<atomic_exec::Statement, atomic_exec::ExecError> {
        Ok(self.0.statement())
    }

    fn open(
        &self,
        request: &atomic_exec::Open,
    ) -> Result<atomic_exec::Workspace, atomic_exec::ExecError> {
        let mut workspace = self.0.shared().open(request)?;
        workspace.denied.clear();
        Ok(workspace)
    }

    fn run(
        &self,
        command: &atomic_exec::Command,
    ) -> Result<atomic_exec::Completed, atomic_exec::ExecError> {
        self.0.shared().run(command)
    }

    fn criterion_exclusions(
        &self,
        _: &std::path::Path,
    ) -> Result<Vec<std::path::PathBuf>, atomic_exec::ExecError> {
        Ok(Vec::new())
    }

    fn close(&self, workspace: &atomic_exec::Workspace) -> Result<(), atomic_exec::ExecError> {
        self.0.shared().close(workspace)
    }

    fn exchange(
        &self,
        workspace: &atomic_exec::Workspace,
    ) -> Result<Option<Box<dyn atomic_exec::exchange::Exchange>>, atomic_exec::ExecError> {
        self.0.shared().exchange(workspace)
    }
}

/// Unpadded base64url, for a test token.
pub fn b64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().fold(0u32, |n, b| (n << 8) | u32::from(*b)) << (8 * (3 - chunk.len()));
        for i in 0..=chunk.len() {
            out.push(char::from(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize]));
        }
    }
    out
}

/// A provider's answer that is not a success, as a lite call makes one of a
/// status and a body, for a test that wants the error a provider's failure
/// becomes — with its excerpt of the body — without a server to answer. What
/// a span says of it is the status and the type of error the body names, if
/// it names one; what no span carries is the body's own text.
pub fn provider_failure(url: &str, status: u16, body: &str) -> anyhow::Error {
    crate::lite::provider_failure(url, status, body)
}

/// An unsigned ChatGPT id token, as a test issuer would hand out, for
/// `email` on a Plus plan in workspace `account`.
pub fn fake_id_token(email: &str, account: &str) -> String {
    format!(
        "{}.{}.sig",
        b64url(br#"{"alg":"none","typ":"JWT"}"#),
        b64url(
            serde_json::json!({
                "email": email,
                "https://api.openai.com/auth": {
                    "chatgpt_plan_type": "plus",
                    "chatgpt_account_id": account,
                    "chatgpt_user_id": "user-1",
                },
            })
            .to_string()
            .as_bytes()
        )
    )
}
