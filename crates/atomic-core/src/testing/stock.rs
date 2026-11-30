// SPDX-License-Identifier: Apache-2.0

//! A stock Codex client of a hosted app-server, for tests: Codex's own
//! remote client, attached to a socket as `codex --remote unix://<socket>`
//! attaches, which reads threads and answers their approvals.

use codex_app_server_client::{
    AppServerEvent, RemoteAppServerClient, RemoteAppServerConnectArgs, RemoteAppServerEndpoint,
};
use codex_app_server_protocol::{JSONRPCRequest, RequestId, ServerRequest};
use codex_core_api::AbsolutePathBuf;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

/// Codex's remote client, attached to a hosted app-server.
pub struct StockClient {
    client: RemoteAppServerClient,
    next: AtomicI64,
}

/// What an approval a stock client is asked for is of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalKind {
    /// A command, or a command's network access.
    Command,
    /// A file change.
    FileChange,
}

/// An approval a stock client is asked for.
#[derive(Debug)]
pub struct Approval {
    /// What it is of.
    pub kind: ApprovalKind,
    /// Its parameters, as the server sent them.
    pub params: Value,
    id: RequestId,
}

/// Wait, a minute at most, until `link` exists.
pub async fn wait_for(link: &Path) {
    let until = Instant::now() + Duration::from_secs(60);
    while link.symlink_metadata().is_err() {
        assert!(Instant::now() < until, "no {}", link.display());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

impl StockClient {
    /// Attach to the app-server at `socket`, a link or the socket itself.
    pub async fn attach(socket: &Path) -> Self {
        let client = RemoteAppServerClient::connect(RemoteAppServerConnectArgs {
            required_human_approval: false,
            endpoint: RemoteAppServerEndpoint::UnixSocket {
                socket_path: AbsolutePathBuf::from_absolute_path(socket).expect("absolute"),
            },
            client_name: "codex-tui".into(),
            client_version: "0.0.0".into(),
            experimental_api: true,
            mcp_server_openai_form_elicitation: false,
            opt_out_notification_methods: Vec::new(),
            channel_capacity: 1024,
        })
        .await
        .expect("a stock client attached to the socket");
        Self {
            client,
            next: AtomicI64::new(1),
        }
    }

    /// Close the connection, as a client that exits does, and wait until it
    /// is closed.
    pub async fn close(self) {
        self.client
            .shutdown()
            .await
            .expect("the stock client closed");
    }

    /// `method` with `params`, and its result; a panic on an error.
    pub async fn request(&self, method: &str, params: Value) -> Value {
        self.try_request(method, params)
            .await
            .unwrap_or_else(|e| panic!("{method} failed: {e}"))
    }

    /// `method` with `params`, and its result, or the server's error as
    /// text.
    pub async fn try_request(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.client
            .request_handle()
            .request_json_rpc(JSONRPCRequest {
                id: RequestId::Integer(1_000_000 + id),
                method: method.into(),
                params: Some(params),
                trace: None,
            })
            .await
            .expect("the request was sent")
            .map_err(|e| format!("{e:?}"))
    }

    /// The id of the thread named `name`, as `thread/list` lists it, within
    /// a minute.
    pub async fn thread_named(&self, name: &str) -> String {
        let until = Instant::now() + Duration::from_secs(60);
        loop {
            let listed = self.request("thread/list", json!({})).await;
            let found = listed["data"]
                .as_array()
                .expect("a list")
                .iter()
                .find(|t| t["name"] == json!(name))
                .and_then(|t| t["id"].as_str())
                .map(str::to_owned);
            if let Some(found) = found {
                return found;
            }
            assert!(Instant::now() < until, "no thread named {name}: {listed}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Follow the thread named `name`, as a terminal client resuming it
    /// does, and give its id.
    pub async fn follow(&self, name: &str) -> String {
        let id = self.thread_named(name).await;
        self.request("thread/resume", json!({ "threadId": id }))
            .await;
        id
    }

    /// The next approval this client is asked for, within `patience`.
    pub async fn next_approval(&mut self, patience: Duration) -> Option<Approval> {
        let wait = async {
            loop {
                match self.client.next_event().await {
                    Some(AppServerEvent::ServerRequest(request)) => match *request {
                        ServerRequest::CommandExecutionRequestApproval { request_id, params } => {
                            return Approval {
                                kind: ApprovalKind::Command,
                                params: serde_json::to_value(params).expect("params"),
                                id: request_id,
                            };
                        }
                        ServerRequest::FileChangeRequestApproval { request_id, params } => {
                            return Approval {
                                kind: ApprovalKind::FileChange,
                                params: serde_json::to_value(params).expect("params"),
                                id: request_id,
                            };
                        }
                        _ => {}
                    },
                    Some(AppServerEvent::Disconnected { message }) => {
                        panic!("the stock client was disconnected: {message}")
                    }
                    Some(_) => {}
                    None => panic!("the stock client's events ended"),
                }
            }
        };
        tokio::time::timeout(patience, wait).await.ok()
    }

    /// Answer `approval` with `response`, such as `{"decision": "accept"}`.
    pub async fn answer(&self, approval: &Approval, response: Value) {
        self.client
            .resolve_server_request(approval.id.clone(), response)
            .await
            .expect("the answer was sent");
    }
}
