// SPDX-License-Identifier: Apache-2.0
//! In-process Node-API binding (`@atomic/native`) for Node.js, Deno, and Bun.
//!
//! Exposes [`atomic_host::AtomicHost`] directly over N-API without fixed C-ABI buffers:
//! - Single shared `AtomicHost` (pooled HTTP client, shared Tokio RT, shared `Durare` journal)
//! - Unbounded async `Promise` replies via `napi-rs`
//! - Immediate `AbortSignal` -> `CancellationToken` propagation via `cancel(callId)`
//! - Push `HostEvent` streaming via `ThreadsafeFunction` (no polling)

// `#[napi]` proc-macro expansion generates `extern "C"` N-API FFI shims (`unsafe`)
// and undocumented class helper `impl` methods on exported structs.
#![allow(unsafe_code, missing_docs)]

use atomic_host::{AtomicHost as CoreHost, HostConfig};
use napi::bindgen_prelude::*;
use napi::threadsafe_function::{
    ErrorStrategy, ThreadSafeCallContext, ThreadsafeFunction, ThreadsafeFunctionCallMode,
};
use napi_derive::napi;
use serde_json::json;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use tokio::task::JoinHandle;

/// Options passed when constructing an [`AtomicHost`] from JavaScript / TypeScript.
#[napi(object)]
pub struct NativeHostOptions {
    /// Path to the durable SQLite database backing `Durare` (default: `.atomic/durare.sqlite`).
    pub db_path: Option<String>,
    /// Optional project identifier recorded alongside `Durare` runs.
    pub project: Option<String>,
    /// Optional override for the OpenAI-compatible model endpoint base URL.
    pub base_url: Option<String>,
    /// Optional override for the model identifier.
    pub model: Option<String>,
}

/// In-process Node-API handle to Atomic 0.4's `Durare`-backed [`CoreHost`].
#[napi]
pub struct AtomicHost {
    inner: Arc<CoreHost>,
    next_sub_id: AtomicU32,
    subscribers: Mutex<HashMap<u32, JoinHandle<()>>>,
}

#[napi]
impl AtomicHost {
    /// Opens an [`AtomicHost`] backed by SQLite `Durare` and recovers any pending journal workflows.
    #[napi(constructor)]
    pub fn new(options: Option<NativeHostOptions>) -> Result<Self> {
        let cfg = match options {
            Some(opts) => HostConfig {
                db_path: opts
                    .db_path
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from(".atomic/durare.sqlite")),
                project: opts.project,
                base_url: opts.base_url,
                model: opts.model,
                turn_timeout: None,
            },
            None => HostConfig {
                db_path: PathBuf::from(".atomic/durare.sqlite"),
                ..HostConfig::default()
            },
        };
        let inner = napi::bindgen_prelude::block_on(CoreHost::open(cfg))
            .map_err(|e| Error::from_reason(format!("{e:#}")))?;
        Ok(Self {
            inner,
            next_sub_id: AtomicU32::new(1),
            subscribers: Mutex::new(HashMap::new()),
        })
    }

    /// Invokes any canonical `Host` RPC method asynchronously without buffer size limits.
    #[napi]
    pub async fn call(
        &self,
        method: String,
        params_json: String,
        call_id: Option<String>,
    ) -> Result<String> {
        let params: serde_json::Value = serde_json::from_str(&params_json)
            .map_err(|e| Error::from_reason(format!("invalid params JSON: {e}")))?;
        let reply = match self.inner.dispatch(&method, params, call_id).await {
            Ok(result) => json!({ "result": result }),
            Err(error) => json!({ "error": error }),
        };
        Ok(reply.to_string())
    }

    /// Immediately cancels an in-flight Rust `LiteRuntime` or `CodexRuntime` turn.
    #[napi]
    pub fn cancel(&self, call_id: String) -> bool {
        self.inner.cancel(&call_id)
    }

    /// Subscribes to push `HostEvent` notifications from Rust without JS polling.
    ///
    /// Returns a subscription ID that can be passed to [`Self::unsubscribe`].
    #[napi(ts_args_type = "callback: (eventJson: string) => void")]
    pub fn subscribe(&self, callback: JsFunction) -> Result<u32> {
        let tsfn: ThreadsafeFunction<String, ErrorStrategy::Fatal> = callback
            .create_threadsafe_function(0, |ctx: ThreadSafeCallContext<String>| {
                ctx.env.create_string(&ctx.value).map(|v| vec![v])
            })?;
        let mut rx = self.inner.subscribe();
        let handle = napi::bindgen_prelude::spawn(async move {
            while let Ok(event) = rx.recv().await {
                if let Ok(encoded) = serde_json::to_string(&event) {
                    tsfn.call(encoded, ThreadsafeFunctionCallMode::NonBlocking);
                }
            }
        });
        let id = self.next_sub_id.fetch_add(1, Ordering::Relaxed);
        let mut guard = self
            .subscribers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.insert(id, handle);
        Ok(id)
    }

    /// Cancels a previously registered [`Self::subscribe`] listener.
    #[napi]
    pub fn unsubscribe(&self, id: u32) -> bool {
        let mut guard = self
            .subscribers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(handle) = guard.remove(&id) {
            handle.abort();
            true
        } else {
            false
        }
    }

    /// Shuts down in-flight turns and event tasks cleanly.
    #[napi]
    pub async fn close(&self) -> Result<()> {
        self.inner.shutdown().await;
        let handles: Vec<JoinHandle<()>> = {
            let mut guard = self
                .subscribers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.drain().map(|(_, handle)| handle).collect()
        };
        for handle in handles {
            handle.abort();
        }
        Ok(())
    }
}
