// SPDX-License-Identifier: Apache-2.0
//! Standalone framed NDJSON Host server (`atomic-host-ipc`) backed by `atomic-durable::Durare`.

use anyhow::Result;
use atomic_host::{AtomicHost, HostConfig, ipc::serve_stream};
use std::env;
use std::path::PathBuf;

#[tokio::main]
async fn main() -> Result<()> {
    let mut db_path = PathBuf::from(".atomic/durare.sqlite");
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--db"
            && let Some(val) = args.next()
        {
            db_path = PathBuf::from(val);
        }
    }

    let host = AtomicHost::open(HostConfig {
        db_path,
        ..Default::default()
    })
    .await?;

    let result = serve_stream(host.clone(), tokio::io::stdin(), tokio::io::stdout()).await;
    host.shutdown().await;
    result
}
