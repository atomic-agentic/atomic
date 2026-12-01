// SPDX-License-Identifier: Apache-2.0
//! Framed NDJSON IPC server (`atomic host` / `atomic-host-ipc`) backed by `AtomicHost`.
//! Speaks the exact wire format consumed by `IpcHostClient` in `packages/atomic-tsx/src/host-bridge.ts`.

use crate::AtomicHost;
use crate::protocol::{HostErrorWire, HostRpcCall, HostRpcReply};
use anyhow::Result;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

/// Serves one framed NDJSON client session with concurrent RPC dispatch and push event streaming.
pub async fn serve_stream<R, W>(host: Arc<AtomicHost>, reader: R, mut writer: W) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (tx, mut rx) = mpsc::channel::<String>(256);

    // Forward push HostEvents to the client on the same framed channel.
    let mut events = host.subscribe();
    let event_tx = tx.clone();
    let event_task = tokio::spawn(async move {
        while let Ok(event) = events.recv().await {
            if let Ok(line) = serde_json::to_string(&HostRpcReply::Event { event })
                && event_tx.send(line).await.is_err()
            {
                break;
            }
        }
    });

    // Dedicated writer task so concurrent RPC replies & events never interleave bytes.
    let write_task = tokio::spawn(async move {
        while let Some(mut line) = rx.recv().await {
            line.push('\n');
            if writer.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            let _ = writer.flush().await;
        }
    });

    let mut lines = BufReader::new(reader).lines();
    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let call: HostRpcCall = match serde_json::from_str(trimmed) {
            Ok(call) => call,
            Err(err) => {
                let err_line = serde_json::to_string(&HostRpcReply::Error {
                    id: 0,
                    error: HostErrorWire {
                        code: "protocol",
                        message: err.to_string(),
                    },
                })?;
                let _ = tx.send(err_line).await;
                continue;
            }
        };

        let host_clone = Arc::clone(&host);
        let reply_tx = tx.clone();
        tokio::spawn(async move {
            let call_id = call
                .params
                .get("callId")
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned);
            let reply = match host_clone
                .dispatch(&call.method, call.params, call_id)
                .await
            {
                Ok(result) => HostRpcReply::Result {
                    id: call.id,
                    result,
                },
                Err(error) => HostRpcReply::Error { id: call.id, error },
            };
            if let Ok(encoded) = serde_json::to_string(&reply) {
                let _ = reply_tx.send(encoded).await;
            }
        });
    }

    drop(tx);
    event_task.abort();
    let _ = write_task.await;
    Ok(())
}
