// SPDX-License-Identifier: Apache-2.0
//! Framed NDJSON IPC server (`atomic host`) backed by `AtomicHost`.
//! Speaks the exact wire format consumed by `IpcHostClient` in `packages/atomic-tsx/src/host-bridge.ts`.

use crate::protocol::{HostErrorWire, HostRpcCall, HostRpcReply};
use crate::{AtomicHost, MAX_FRAME_BYTES};
use anyhow::{Result, bail};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Semaphore, broadcast, mpsc};
use tokio::task::JoinSet;

const MAX_CONCURRENT_RPCS: usize = 64;

/// Reads a single LF-delimited UTF-8 line bounded to `max_bytes`.
async fn read_bounded_line<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    max_bytes: usize,
) -> Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if buf.len().saturating_add(take) > max_bytes {
                bail!("IPC frame exceeds {max_bytes} byte limit");
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            break;
        }
        if buf.len().saturating_add(available.len()) > max_bytes {
            bail!("IPC frame exceeds {max_bytes} byte limit");
        }
        buf.extend_from_slice(available);
        let consumed = available.len();
        reader.consume(consumed);
    }
    let line = String::from_utf8(buf)?;
    Ok(Some(line))
}

/// Serves one framed NDJSON client session with bounded concurrent RPC dispatch and push event streaming.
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
        loop {
            match events.recv().await {
                Ok(event) => {
                    if let Ok(line) = serde_json::to_string(&HostRpcReply::Event { event })
                        && event_tx.send(line).await.is_err()
                    {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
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

    let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_RPCS));
    let mut in_flight_rpcs = JoinSet::new();
    let mut buf_reader = BufReader::new(reader);

    let read_result: Result<()> = async {
        while let Some(line) = read_bounded_line(&mut buf_reader, MAX_FRAME_BYTES).await? {
            while in_flight_rpcs.try_join_next().is_some() {}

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
                    if tx.send(err_line).await.is_err() {
                        break;
                    }
                    continue;
                }
            };

            let Ok(permit) = Arc::clone(&semaphore).acquire_owned().await else {
                break;
            };
            let host_clone = Arc::clone(&host);
            let reply_tx = tx.clone();
            in_flight_rpcs.spawn(async move {
                let _permit = permit;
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
        Ok(())
    }
    .await;

    in_flight_rpcs.abort_all();
    while in_flight_rpcs.join_next().await.is_some() {}
    drop(tx);
    event_task.abort();
    let _ = write_task.await;
    read_result
}
