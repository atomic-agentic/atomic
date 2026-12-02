// SPDX-License-Identifier: Apache-2.0

//! A standalone MDX file runs in its own renderer and journal. Only the host
//! chooses the database, provider, journal and epoch.
use crate::runs::{RunArgs, new_run_id, print_result};
use anyhow::{Context, Result, bail, ensure};
use atomic_core::{
    renderer_child::{Bootstrap, CONFINED_CHILD_ARG},
    renderer_mdx, renderer_parent,
    state::ProjectState,
};
use atomic_host::{AtomicHost, HostConfig, protocol::HostRpcCall};
use serde_json::{Value, json};
use std::{io::Read, path::Path, process::Command, time::Duration};

pub(crate) fn is_entry(target: &str) -> bool {
    target.ends_with(".mdx") && !target.ends_with(".atom.mdx")
}

pub(crate) async fn run(args: RunArgs, project: Option<&Path>, json: bool) -> Result<()> {
    ensure!(
        cfg!(target_os = "linux"),
        "standalone MDX requires the Linux renderer sandbox"
    );
    ensure!(
        project.is_none()
            && args.input.is_none()
            && args.data.is_none()
            && args.graph_epic.is_none()
            && args.fixture.is_none()
            && args.run_id.is_none()
            && args.engine.profile.is_none()
            && args.engine.runner.is_none()
            && args.engine.executor_id.is_none()
            && args.engine.backend_wait.is_none()
            && args.engine.model_api_key_env.is_none(),
        "standalone MDX accepts --model, --model-base-url and --json"
    );
    #[cfg(feature = "dev-failpoints")]
    ensure!(
        args.fail_at.is_none(),
        "workflow failpoints require a workflow entry"
    );

    let path =
        std::fs::canonicalize(&args.target).with_context(|| format!("open {}", args.target))?;
    let mut open = std::fs::OpenOptions::new();
    open.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut open, libc::O_NONBLOCK);
    let file = open.open(&path).context("open MDX source")?;
    ensure!(
        file.metadata()?.is_file(),
        "MDX entry must be a regular file"
    );
    const MAX_SOURCE: u64 = 1024 * 1024;
    let mut source = String::new();
    file.take(MAX_SOURCE + 1).read_to_string(&mut source)?;
    ensure!(source.len() as u64 <= MAX_SOURCE, "MDX entry exceeds 1 MiB");
    let filename = path
        .file_name()
        .and_then(|s| s.to_str())
        .context("expected a UTF-8 MDX filename")?;
    let graph = renderer_mdx::standalone(filename, &source)?;
    let journal = new_run_id()?;
    let state = ProjectState::resolve(path.parent().context("MDX source directory")?)?;
    state.create()?;
    let _lock = state.lock_execution("run")?;
    let host = AtomicHost::open(HostConfig {
        db_path: state.private_dir().join("mdx.sqlite"),
        project: Some(state.id()),
        base_url: args.engine.model_base_url,
        model: args.engine.model,
        ..Default::default()
    })
    .await?;
    let result = run_journal(&host, &journal, graph).await;
    host.shutdown().await;
    let output = result?;
    if !json && let Some(answer) = output.as_str() {
        println!("{}", atomic_core::terminal::block(answer));
        return Ok(());
    }
    print_result(&journal, &output, json)
}

async fn host_call(host: &AtomicHost, method: &str, params: Value) -> Result<Value> {
    host.dispatch(method, params, None)
        .await
        .map_err(|e| anyhow::anyhow!("{}: {}", e.code, e.message))
}

async fn run_journal(host: &AtomicHost, journal: &str, mut graph: Bootstrap) -> Result<Value> {
    host_call(
        host,
        "createJournal",
        json!({"journal":journal, "durable":true}),
    )
    .await?;
    let claim = host_call(
        host,
        "claim",
        json!({"journal":journal, "worker":"atomic-mdx", "ttlMs":60000}),
    )
    .await?;
    ensure!(claim["status"] == "held", "MDX journal claim was refused");
    let epoch = claim["epoch"]
        .as_i64()
        .context("MDX journal claim is missing its epoch")?;
    graph.env.insert("JOURNAL".into(), journal.into());
    graph.env.insert("EPOCH".into(), epoch.to_string());
    let result = drive(host, journal, epoch, &graph).await;
    let (status, output) = match &result {
        Ok(value) => ("done", value),
        Err(error) => {
            // Durare finishes a journal on a root settlement. A renderer
            // that died or was refused can no longer publish one itself.
            if root_settlement(host, journal, epoch).await?.is_none() {
                let entry = json!({"key":[{"name":journal},{"name":"$settle"}],
                    "kind":"settle","payload":{"status":"failed","output":null}});
                host_call(
                    host,
                    "append",
                    json!({"journal":journal,"epoch":epoch,"entries":[entry]}),
                )
                .await
                .with_context(|| format!("record failed MDX run ({error})"))?;
            }
            ("failed", &Value::Null)
        }
    };
    let close = host_call(
        host,
        "close",
        json!({"journal":journal,"epoch":epoch,"status":status,"result":output}),
    )
    .await;
    let output = result?;
    close?;
    Ok(output)
}

async fn root_settlement(host: &AtomicHost, journal: &str, epoch: i64) -> Result<Option<Value>> {
    let projection = host_call(host, "fold", json!({"journal":journal,"epoch":epoch})).await?;
    let root = json!([{"name":journal},{"name":"$settle"}]);
    projection["entries"]
        .as_array()
        .context("missing journal entries")?
        .iter()
        .find(|e| e["kind"] == "settle" && e["key"] == root)
        .map(|e| {
            e.get("payload")
                .cloned()
                .context("missing settlement payload")
        })
        .transpose()
}

async fn drive(host: &AtomicHost, journal: &str, epoch: i64, graph: &Bootstrap) -> Result<Value> {
    let mut command = Command::new(std::env::current_exe()?);
    command.arg(CONFINED_CHILD_ARG).env_clear().current_dir("/");
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        let parent = std::process::id();
        // SAFETY: the child only sets its death signal and checks its parent
        // before exec. These syscalls allocate nothing and acquire no locks.
        #[allow(unsafe_code)]
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() as u32 != parent {
                    return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                }
                Ok(())
            });
        }
    }
    let mut child =
        renderer_parent::spawn_prepared(command, graph, Duration::from_secs(480)).await?;
    let exchange = async {
        let mut turns = 0;
        while let Some(line) = child.reader.receive().await? {
            let frame: Value = serde_json::from_str(&line)?;
            if let Some(settled) = frame.get("settled") {
                let recorded = root_settlement(host, journal, epoch)
                    .await?
                    .context("renderer exited without a journaled root settlement")?;
                ensure!(
                    recorded == *settled && settled["status"] == "done",
                    "renderer settlement differs from its journal"
                );
                return Ok(settled
                    .get("output")
                    .context("missing settlement output")?
                    .clone());
            }
            let call: HostRpcCall = serde_json::from_value(frame)?;
            let reply =
                scoped_call(host, journal, epoch, &mut turns, &call.method, call.params).await?;
            child
                .writer
                .send(&json!({"id":call.id, "result":reply}))
                .await?;
        }
        bail!("renderer ended before settlement")
    }
    .await;
    if exchange.is_err() {
        child.process.cancel();
    }
    drop(child.writer);
    let exit = child.process.wait().await?;
    if !exit.stderr.is_empty() && !exit.status.success() {
        return Err(exchange
            .err()
            .unwrap_or_else(|| anyhow::anyhow!("MDX renderer failed"))
            .context(exit.stderr.trim().to_owned()));
    }
    let output = exchange?;
    ensure!(
        exit.status.success(),
        "MDX renderer exited with {}",
        exit.status
    );
    Ok(output)
}

async fn scoped_call(
    host: &AtomicHost,
    journal: &str,
    epoch: i64,
    turns: &mut u32,
    method: &str,
    params: Value,
) -> Result<Value> {
    ensure!(
        params["journal"] == journal && params["epoch"] == epoch,
        "renderer requested a different journal or epoch"
    );
    match method {
        "fold" => {}
        "append" => {
            let entries = params["entries"]
                .as_array()
                .context("expected renderer entries")?;
            for e in entries {
                ensure!(
                    matches!(
                        e["kind"].as_str(),
                        Some("read" | "state" | "settle" | "delivery")
                    ),
                    "renderer cannot append a host-owned entry"
                );
                ensure!(
                    e["key"][0] == json!({"name":journal}),
                    "entry is outside the renderer scope"
                );
            }
        }
        "turn" => {
            ensure!(
                params["key"][0] == json!({"name":journal})
                    && params["agent"]["engine"] == "lite"
                    && params["agent"]["model"].is_null()
                    && params["reserveTokens"].is_null(),
                "renderer turn exceeds the configured Lite authority"
            );
            ensure!(*turns < 4, "standalone agent exceeded its four-turn budget");
            *turns += 1;
            return checked_turn(host, params).await;
        }
        _ => bail!("renderer cannot call host method {method}"),
    }
    host_call(host, method, params).await
}

/// Check provider-supplied arguments against the full tool schema before the
/// renderer receives the turn acknowledgment and can invoke the handler.
async fn checked_turn(host: &AtomicHost, params: Value) -> Result<Value> {
    let mut validators = std::collections::BTreeMap::new();
    let registry = atomic_schema::registry::Registry::new();
    if let Some(tools) = params["agent"].get("tools") {
        for tool in tools.as_array().context("expected tool declarations")? {
            let name = tool["name"]
                .as_str()
                .context("missing tool name")?
                .to_owned();
            let schema = tool.get("parameters").context("missing tool schema")?;
            ensure!(
                validators
                    .insert(name, registry.validator_for(schema)?)
                    .is_none(),
                "duplicate tool declaration"
            );
        }
    }
    let fold = json!({"journal":params["journal"],"epoch":params["epoch"]});
    let key = params["key"].clone();
    let response = host_call(host, "turn", params).await?;
    let projection = host_call(host, "fold", fold).await?;
    let turn = projection["entries"]
        .as_array()
        .context("missing journal entries")?
        .iter()
        .find(|e| e["kind"] == "turn" && e["key"] == key)
        .context("missing recorded model turn")?;
    for call in turn["payload"]["toolCalls"]
        .as_array()
        .context("missing model tool calls")?
    {
        let name = call["name"].as_str().context("missing model tool name")?;
        let schema = validators
            .get(name)
            .with_context(|| format!("model requested unknown tool {name}"))?;
        let args = call
            .get("arguments")
            .context("missing model tool arguments")?;
        schema
            .validate(args)
            .map_err(|err| anyhow::anyhow!("invalid arguments for tool {name}: {err}"))?;
    }
    Ok(response)
}
